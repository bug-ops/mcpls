//! Coalescing of events per path, the bounded record of files already
//! reported, and the classification of what an event left on disk.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use ignore::WalkBuilder;

use super::source::{EventFlag, EventHint, is_package_dir, is_skipped};
use crate::lsp::watch_baseline::Fingerprint;
use crate::lsp::watched_files::FileChangeKind;

/// Most paths pending at once; past it the roots are rescanned instead.
pub const MAX_PENDING_PATHS: usize = 20_000;

/// Most path bytes pending at once, so long paths do not outgrow the count cap.
pub const MAX_PENDING_PATH_BYTES: usize = 8 * 1024 * 1024;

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
pub struct Pending {
    paths: BTreeMap<PathBuf, PathEvents>,
    /// The bytes of every path in `paths`.
    bytes: usize,
}

/// [`MAX_PENDING_PATHS`] or [`MAX_PENDING_PATH_BYTES`] was reached.
#[derive(Debug, PartialEq, Eq)]
pub struct PendingFull;

impl Pending {
    /// Merges `hint` into the events of `path`.
    pub fn add(&mut self, path: PathBuf, hint: EventHint) -> Result<(), PendingFull> {
        if path.as_os_str().len() > MAX_PATH_BYTES {
            return Ok(());
        }
        if let Some(events) = self.paths.get_mut(&path) {
            events.hints = events.hints.union(hint);
            return Ok(());
        }
        let bytes = self.bytes.saturating_add(path.as_os_str().len());
        if self.paths.len() >= MAX_PENDING_PATHS || bytes > MAX_PENDING_PATH_BYTES {
            return Err(PendingFull);
        }
        self.bytes = bytes;
        self.paths.insert(
            path,
            PathEvents {
                first: hint,
                hints: hint,
            },
        );
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    pub fn clear(&mut self) {
        self.paths.clear();
        self.bytes = 0;
    }

    pub fn take(&mut self) -> Vec<(PathBuf, PathEvents)> {
        self.bytes = 0;
        std::mem::take(&mut self.paths).into_iter().collect()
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

/// The modification time of `metadata`; a file system that records none reads
/// as the epoch, so a sweep never takes the file for news.
fn modified_or_epoch(metadata: &std::fs::Metadata) -> SystemTime {
    metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Looks `path` up; blocks.
pub fn observe(path: &Path) -> Observed {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Observed::File(modified_or_epoch(&metadata)),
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
pub fn classify(batch: Vec<(PathBuf, PathEvents, Observed)>, known: &mut KnownPaths) -> Classified {
    let mut out = Classified::default();
    // A removed directory expands to files that may have events of their own.
    let mut reported_gone = HashSet::new();
    for (path, events, observed) in batch {
        match observed {
            Observed::File(modified) => {
                let appeared = events
                    .hints
                    .intersects(EventHint::of(EventFlag::Create).with(EventFlag::RenameTo));
                // A reported file stays `Changed`: FSEvents keeps its create flag.
                let kind = if appeared
                    && !events.first.intersects(EventHint::of(EventFlag::Remove))
                    && !known.contains(&path)
                {
                    if events.hints.intersects(EventHint::of(EventFlag::RenameTo)) {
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
                let never_seen =
                    events.first.intersects(EventHint::of(EventFlag::Create)) && below.is_empty();
                if never_seen
                    || events
                        .hints
                        .within(EventHint::of(EventFlag::Create).with(EventFlag::Modify))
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
                let appeared = EventHint::of(EventFlag::Create)
                    .with(EventFlag::RenameTo)
                    .with(EventFlag::Folder);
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
        /// `None` where the platform or the clock cannot tell a rewrite.
        fingerprint: Option<Fingerprint>,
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

/// Whether a [`walk`] read everything it was asked to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Reading {
    /// Every entry below the start was read, or vanished meanwhile.
    #[default]
    Whole,
    /// Some entry could not be read (permission denied or another I/O error),
    /// so what lies below it was not seen.
    Unreadable,
}

impl Found {
    /// The path found.
    pub fn path(&self) -> &Path {
        match self {
            Self::Dir(path) | Self::File { path, .. } => path,
        }
    }
}

impl Reading {
    /// Whether an entry that failed with `error` leaves the reading short; an
    /// entry that vanished does not.
    fn after(self, error: Option<&std::io::Error>) -> Self {
        // `NotADirectory`: a directory swapped for a file while it was walked.
        if error.is_some_and(|error| {
            matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            )
        }) {
            self
        } else {
            Self::Unreadable
        }
    }
}

/// Most unreadable directories remembered by name.
pub const MAX_GAP_DIRS: usize = 1024;

/// Where a walk could not read.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Gaps {
    /// The directories, at most one past [`MAX_GAP_DIRS`].
    pub dirs: BTreeSet<PathBuf>,
    /// Whether a failure named no place.
    pub unplaced: bool,
}

impl Gaps {
    /// Notes a failure at `path`: the directory itself, or the one holding it.
    fn note(&mut self, path: Option<&Path>) {
        let directory = path.and_then(|path| {
            if std::fs::symlink_metadata(path).is_ok_and(|found| found.is_dir()) {
                Some(path)
            } else {
                path.parent()
            }
        });
        match directory {
            Some(directory) if self.dirs.len() <= MAX_GAP_DIRS => {
                self.dirs.insert(directory.to_path_buf());
            }
            Some(_) => {}
            None => self.unplaced = true,
        }
    }
}

fn failed_path(error: &ignore::Error) -> Option<&Path> {
    match error {
        ignore::Error::WithPath { path, .. } => Some(path),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
            failed_path(err)
        }
        _ => None,
    }
}

/// Lists everything below `start`, itself below `root`, that the skip rules
/// admit, never following symlinks, until `visit` breaks. A `start` that is no
/// longer a real directory below `root` is not listed. Blocks.
pub fn walk(
    root: &Path,
    start: &Path,
    visit: impl FnMut(Found) -> std::ops::ControlFlow<()>,
) -> Reading {
    walk_noting(root, start, &mut Gaps::default(), visit)
}

/// [`walk`], noting in `gaps` what it could not read.
pub fn walk_noting(
    root: &Path,
    start: &Path,
    gaps: &mut Gaps,
    mut visit: impl FnMut(Found) -> std::ops::ControlFlow<()>,
) -> Reading {
    let mut reading = Reading::Whole;
    if !is_real_directory(root, start) {
        return reading;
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
    for entry in walker {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                if Reading::Whole.after(error.io_error()) == Reading::Unreadable {
                    reading = Reading::Unreadable;
                    gaps.note(failed_path(&error));
                }
                continue;
            }
        };
        if entry.depth() == 0 {
            continue;
        }
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        let found = if file_type.is_dir() {
            Found::Dir(entry.into_path())
        } else if file_type.is_file() {
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) => {
                    if Reading::Whole.after(error.io_error()) == Reading::Unreadable {
                        reading = Reading::Unreadable;
                        gaps.note(Some(entry.path()));
                    }
                    continue;
                }
            };
            Found::File {
                modified: modified_or_epoch(&metadata),
                created: metadata.created().ok(),
                fingerprint: Fingerprint::of(&metadata),
                path: entry.into_path(),
            }
        } else {
            continue;
        };
        if visit(found).is_break() {
            break;
        }
    }
    reading
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use super::*;

    #[test]
    fn a_directory_swapped_for_a_file_leaves_the_reading_whole() {
        for kind in [
            std::io::ErrorKind::NotFound,
            std::io::ErrorKind::NotADirectory,
        ] {
            let error = std::io::Error::from(kind);
            assert_eq!(Reading::Whole.after(Some(&error)), Reading::Whole);
        }
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(Reading::Whole.after(Some(&denied)), Reading::Unreadable);
    }

    const NOW: SystemTime = SystemTime::UNIX_EPOCH;

    fn classify_with(
        batch: Vec<(PathBuf, PathEvents)>,
        observed: &[Observed],
        known: &mut KnownPaths,
    ) -> Classified {
        assert_eq!(batch.len(), observed.len());
        let seen = batch
            .into_iter()
            .zip(observed)
            .map(|((path, events), observed)| (path, events, *observed))
            .collect();
        classify(seen, known)
    }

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
        let events = batch(&[(
            "/ws/a",
            &[
                EventHint::of(EventFlag::Create),
                EventHint::of(EventFlag::Remove),
            ],
        )]);

        let out = classify_with(events, &[Observed::Absent], &mut known);

        assert_eq!(out, Classified::default());
    }

    #[test]
    fn deleting_a_reported_file_or_one_that_existed_is_reported() {
        let mut known = KnownPaths::default();
        known.insert(PathBuf::from("/ws/a"), NOW);
        let events = batch(&[
            (
                "/ws/a",
                &[
                    EventHint::of(EventFlag::Create),
                    EventHint::of(EventFlag::Remove),
                ],
            ),
            (
                "/ws/b",
                &[
                    EventHint::of(EventFlag::Modify),
                    EventHint::of(EventFlag::Remove),
                ],
            ),
        ]);

        let out = classify_with(events, &[Observed::Absent, Observed::Absent], &mut known);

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
        let events = batch(&[("/ws/a", &[EventHint::of(EventFlag::RenameFrom)])]);

        let out = classify_with(events, &[Observed::Absent], &mut known);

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
            ("/ws/b", &[EventHint::of(EventFlag::Remove)]),
            ("/ws/b/f1", &[EventHint::of(EventFlag::Remove)]),
            (
                "/ws/b/f2",
                &[
                    EventHint::of(EventFlag::Modify),
                    EventHint::of(EventFlag::Remove),
                ],
            ),
        ]);
        let gone = [Observed::Absent; 3];

        let out = classify_with(events, &gone, &mut known);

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
            (
                "/ws/new",
                &[
                    EventHint::of(EventFlag::Create),
                    EventHint::of(EventFlag::Modify),
                ],
            ),
            ("/ws/old", &[EventHint::of(EventFlag::Modify)]),
            (
                "/ws/replaced",
                &[
                    EventHint::of(EventFlag::Remove),
                    EventHint::of(EventFlag::Create),
                ],
            ),
        ]);
        let file = Observed::File(NOW);

        let out = classify_with(events, &[file, file, file], &mut known);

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
            ("/ws/unseen", &[EventHint::of(EventFlag::RenameTo)]),
            ("/ws/seen", &[EventHint::of(EventFlag::RenameTo)]),
            (
                "/ws/both",
                &[
                    EventHint::of(EventFlag::Create),
                    EventHint::of(EventFlag::RenameTo),
                ],
            ),
        ]);
        let file = Observed::File(NOW);

        let out = classify_with(events, &[file, file, file], &mut known);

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
            ("/ws/node_modules/pkg", &[EventHint::of(EventFlag::Create)]),
            ("/ws/src", &[EventHint::of(EventFlag::RenameTo)]),
        ]);

        let out = classify_with(events, &[Observed::Dir, Observed::Dir], &mut known);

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
                .add(
                    PathBuf::from(index.to_string()),
                    EventHint::of(EventFlag::Modify),
                )
                .unwrap();
        }

        assert_eq!(
            pending.add(PathBuf::from("more"), EventHint::of(EventFlag::Modify)),
            Err(PendingFull)
        );
        assert_eq!(
            pending.add(PathBuf::from("0"), EventHint::of(EventFlag::Remove)),
            Ok(())
        );
    }

    #[test]
    fn a_lookup_tells_files_directories_and_absence_apart() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "x").unwrap();

        assert_matches!(observe(&file), Observed::File(_));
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
        let events = batch(&[("/ws/link", &[EventHint::of(EventFlag::Create)])]);
        assert_eq!(
            classify_with(events, &[Observed::Other], &mut known),
            Classified::default()
        );
    }

    #[test]
    fn pending_ignores_overlong_paths_and_can_be_emptied() {
        let mut pending = Pending::default();
        assert!(pending.is_empty());
        let too_long = PathBuf::from("a".repeat(MAX_PATH_BYTES + 1));

        pending
            .add(too_long, EventHint::of(EventFlag::Modify))
            .unwrap();
        assert!(pending.is_empty());
        let longest = PathBuf::from("a".repeat(MAX_PATH_BYTES));
        pending
            .add(longest, EventHint::of(EventFlag::Modify))
            .unwrap();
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
