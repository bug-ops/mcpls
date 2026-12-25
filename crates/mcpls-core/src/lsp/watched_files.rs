//! The file watchers one connection's server registered through
//! `client/registerCapability` for `workspace/didChangeWatchedFiles`.
//!
//! The reader loop writes the registry before it answers, and the watcher
//! under `runtime/file_watch` takes a [`WatchSnapshot`] of it to pick the
//! changes each server wants. Globs are compiled once per registration, with
//! no lock a reader takes held. A registry lives and dies with its connection.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::SystemTime;

use globset::{Candidate, Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use lsp_types::{
    BaseUri, DidChangeWatchedFilesRegistrationOptions, ErrorCodes, FileChangeType,
    FileSystemWatcher, GlobPattern, Registration, RegistrationParams, UnregistrationParams,
    WatchKind,
};
use serde::Deserialize as _;
use serde_json::Value;
use tokio::sync::{Notify, mpsc};
use tracing::{debug, warn};

use super::client::ClientCommand;
use super::lifecycle::SpawnTrust;
use super::types::{JsonRpcError, JsonRpcReply, RequestId};
use super::watch_baseline::{BASELINE_TTL, RegisteredFlag, WatchBaseline};
use crate::bridge::{WorkspaceRoots, lexically_normalize, uri_to_path};
use crate::config::{ClientFileWatching, CommandStem};
use crate::error::BackgroundTask;
use crate::util::{Flag, FlagSet, lock_std, on_blocking_pool};

/// Most registrations kept for one connection.
const MAX_REGISTRATIONS: usize = 64;

/// Most watchers kept for one connection, over all registrations.
const MAX_WATCHERS: usize = 512;

/// Most watchers parsed for one request. Replacing a registration within the
/// request spends it again, so repeating an id cannot buy unbounded work.
const MAX_PARSED_WATCHERS: usize = 2 * MAX_WATCHERS;

/// Most decoded request bytes waiting in the queue; bounds its memory, which
/// the reply count alone does not.
const MAX_QUEUED_COST: usize = 8 * 1024 * 1024;

/// What an item of a request costs on top of its text.
const ITEM_COST: usize = 64;

/// Longest base URI a queued relative pattern keeps; no real path is longer.
const MAX_QUEUED_BASE_BYTES: usize = 16 * 1024;

/// Most glob and base URI bytes one queued request keeps. Ids and items cost
/// extra, so a request of very many registrations can still be refused.
const MAX_TRIMMED_TEXT: usize = MAX_QUEUED_COST / 2;

/// Longest accepted glob, in bytes.
const MAX_GLOB_BYTES: usize = 1024;

/// Most glob bytes kept for one connection, over all registrations; bounds
/// the compile work a server can queue.
const MAX_TOTAL_GLOB_BYTES: usize = 64 * 1024;

/// Most requests of one connection that wait for their reply to be sent.
const MAX_OWED_REPLIES: usize = 256;

/// Longest accepted registration id, in bytes.
const MAX_REGISTRATION_ID_BYTES: usize = 256;

const DID_CHANGE_WATCHED_FILES: &str = "workspace/didChangeWatchedFiles";

/// The server that watches its own files, so it is not offered the client's.
const SELF_WATCHING_STEM: &str = "rust-analyzer";

/// Whether the platform has an event source mcpls vouches for.
const SUPPORTED_PLATFORM: bool = cfg!(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows"
));

/// Case rule of the platform's default file system.
const CASE_INSENSITIVE: bool = cfg!(any(windows, target_os = "macos"));

/// Whether mcpls offers one server `workspace/didChangeWatchedFiles`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileWatching {
    /// The capability is declared and registrations are recorded.
    Enabled,
    /// No capability; registrations are acknowledged and ignored.
    Disabled,
}

impl FileWatching {
    /// The answer for a server: never in an untrusted workspace or on an
    /// unsupported platform, else the configured `key`, else enabled for
    /// every command but rust-analyzer.
    pub fn resolve(
        trust: &SpawnTrust,
        key: Option<ClientFileWatching>,
        stem: &CommandStem,
    ) -> Self {
        if trust.vetting().is_some() || !SUPPORTED_PLATFORM {
            return Self::Disabled;
        }
        key.map_or_else(
            || {
                if stem.is(SELF_WATCHING_STEM) {
                    Self::Disabled
                } else {
                    Self::Enabled
                }
            },
            Self::from,
        )
    }
}

impl From<ClientFileWatching> for FileWatching {
    fn from(key: ClientFileWatching) -> Self {
        match key {
            ClientFileWatching::Enabled => Self::Enabled,
            ClientFileWatching::Disabled => Self::Disabled,
        }
    }
}

/// What happened to a file, as reported to a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileChangeKind {
    /// The file appeared.
    Created,
    /// The content or metadata changed.
    Changed,
    /// The file is gone.
    Deleted,
}

impl From<FileChangeKind> for FileChangeType {
    fn from(kind: FileChangeKind) -> Self {
        match kind {
            FileChangeKind::Created => Self::Created,
            FileChangeKind::Changed => Self::Changed,
            FileChangeKind::Deleted => Self::Deleted,
        }
    }
}

impl Flag for FileChangeKind {
    /// The bit values of the LSP `WatchKind`.
    fn bit(self) -> u32 {
        match self {
            Self::Created => 0b001,
            Self::Changed => 0b010,
            Self::Deleted => 0b100,
        }
    }
}

/// A set of change kinds; a watcher's own is never empty.
type WatchKinds = FlagSet<FileChangeKind>;

const ALL_KINDS: [FileChangeKind; 3] = [
    FileChangeKind::Created,
    FileChangeKind::Changed,
    FileChangeKind::Deleted,
];

fn all_kinds() -> WatchKinds {
    ALL_KINDS
        .into_iter()
        .fold(WatchKinds::empty(), WatchKinds::with)
}

/// The kinds of a watcher; absent means all, and `None` means none.
fn watch_kinds(kind: Option<WatchKind>) -> Option<WatchKinds> {
    let wanted = kind.map_or(u32::MAX, u32::from);
    let kinds = ALL_KINDS
        .into_iter()
        .filter(|kind| wanted & kind.bit() != 0)
        .fold(WatchKinds::empty(), WatchKinds::with);
    (!kinds.is_empty()).then_some(kinds)
}

/// `path` with `/` separators, which is how globs are written.
fn slashed(path: &Path) -> Cow<'_, str> {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        Cow::Owned(text.replace('\\', "/"))
    } else {
        text
    }
}

/// A directory as its components, folded by the platform's case rule, so a
/// relative base is found by looking up the ancestors of a changed path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct BaseKey(Vec<OsString>);

impl BaseKey {
    fn of(path: &Path) -> Self {
        Self(
            path.components()
                .map(|component| fold(component.as_os_str()))
                .collect(),
        )
    }
}

fn fold(component: &OsStr) -> OsString {
    if CASE_INSENSITIVE {
        component.to_ascii_lowercase()
    } else {
        component.to_os_string()
    }
}

/// A watcher that parsed, not compiled yet.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedWatcher {
    glob: Glob,
    /// What the glob is relative to; `None` for a plain glob.
    base: Option<BaseKey>,
    kinds: WatchKinds,
}

/// Builds one set of `globs`, or `None` when they do not compile together.
type BuildSet = fn(&[&Glob]) -> Option<GlobSet>;

fn build_set(globs: &[&Glob]) -> Option<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for &glob in globs {
        builder.add(glob.clone());
    }
    builder.build().ok()
}

/// The compiled globs of one registration that share what they are relative to.
#[derive(Debug)]
enum PatternSet {
    Joint {
        set: GlobSet,
        /// The kinds of each glob, by its index in `set`.
        kinds: Vec<WatchKinds>,
        /// The kinds every glob wants, so any hit answers for them.
        common: WatchKinds,
    },
    /// The fallback for globs that are too large to compile together.
    PerWatcher(Vec<(GlobSet, WatchKinds)>),
}

impl PatternSet {
    /// `None` when no glob compiles.
    fn compile(members: &[(Glob, WatchKinds)], joint: BuildSet) -> Option<Self> {
        let globs: Vec<&Glob> = members.iter().map(|(glob, _)| glob).collect();
        if let Some(set) = joint(&globs) {
            let kinds: Vec<WatchKinds> = members.iter().map(|&(_, kinds)| kinds).collect();
            let common = kinds
                .iter()
                .fold(all_kinds(), |all, &kinds| all.intersection(kinds));
            return Some(Self::Joint { set, kinds, common });
        }
        let sets: Vec<_> = members
            .iter()
            .filter_map(|(glob, kinds)| build_set(&[glob]).map(|set| (set, *kinds)))
            .collect();
        (!sets.is_empty()).then_some(Self::PerWatcher(sets))
    }

    /// Whether a glob wanting `kind` matches; `hits` is scratch space.
    fn matches(&self, path: &Candidate<'_>, kind: FileChangeKind, hits: &mut Vec<usize>) -> bool {
        match self {
            Self::Joint { set, common, .. } if common.contains(kind) => {
                set.is_match_candidate(path)
            }
            Self::Joint { set, kinds, .. } => {
                set.matches_candidate_into(path, hits);
                hits.iter()
                    .any(|&index| kinds.get(index).is_some_and(|kinds| kinds.contains(kind)))
            }
            Self::PerWatcher(sets) => sets
                .iter()
                .any(|(set, kinds)| kinds.contains(kind) && set.is_match_candidate(path)),
        }
    }
}

/// What one registration costs against the connection's bounds.
#[derive(Debug, Clone, Copy, Default)]
struct Usage {
    watchers: usize,
    glob_bytes: usize,
}

/// One registration compiled, shared by every snapshot until it is replaced.
#[derive(Debug)]
struct RegistrationUnit {
    usage: Usage,
    /// What was compiled, so an identical re-registration reuses the unit.
    source: Vec<ParsedWatcher>,
    plain: Option<Arc<PatternSet>>,
    relative: Vec<(BaseKey, Arc<PatternSet>)>,
}

impl RegistrationUnit {
    /// `None` when no glob compiles.
    fn compile(watchers: Vec<ParsedWatcher>, joint: BuildSet) -> Option<Self> {
        let usage = Usage {
            watchers: watchers.len(),
            glob_bytes: watchers
                .iter()
                .map(|watcher| watcher.glob.glob().len())
                .sum(),
        };
        let mut plain = Vec::new();
        let mut based: HashMap<BaseKey, Vec<(Glob, WatchKinds)>> = HashMap::new();
        for watcher in &watchers {
            let member = (watcher.glob.clone(), watcher.kinds);
            match &watcher.base {
                Some(base) => based.entry(base.clone()).or_default().push(member),
                None => plain.push(member),
            }
        }
        let plain = (!plain.is_empty())
            .then(|| PatternSet::compile(&plain, joint))
            .flatten()
            .map(Arc::new);
        let relative: Vec<_> = based
            .into_iter()
            .filter_map(|(base, members)| {
                PatternSet::compile(&members, joint).map(|set| (base, Arc::new(set)))
            })
            .collect();
        (plain.is_some() || !relative.is_empty()).then_some(Self {
            usage,
            source: watchers,
            plain,
            relative,
        })
    }
}

/// Relative bases as a trie of folded path components, so a path is matched
/// in one descent, linear in its depth.
#[derive(Debug, Default)]
struct BaseTrie {
    /// The sets whose base is this directory.
    sets: Vec<Arc<PatternSet>>,
    children: HashMap<OsString, Self>,
}

impl BaseTrie {
    fn insert(&mut self, base: &BaseKey, set: Arc<PatternSet>) {
        let node = base.0.iter().fold(self, |node, component| {
            node.children.entry(component.clone()).or_default()
        });
        node.sets.push(set);
    }

    fn is_empty(&self) -> bool {
        self.sets.is_empty() && self.children.is_empty()
    }

    fn matches(&self, path: &Path, kind: FileChangeKind, hits: &mut Vec<usize>) -> bool {
        let mut node = self;
        let mut rest = path.components();
        while let Some(component) = rest.next() {
            let child = if CASE_INSENSITIVE {
                node.children.get(&fold(component.as_os_str()))
            } else {
                node.children.get(component.as_os_str())
            };
            let Some(child) = child else {
                return false;
            };
            node = child;
            if node.sets.is_empty() {
                continue;
            }
            let text = slashed(rest.as_path());
            let candidate = Candidate::new(text.as_ref());
            if node
                .sets
                .iter()
                .any(|set| set.matches(&candidate, kind, hits))
            {
                return true;
            }
        }
        false
    }
}

/// The watchers of one registry at one moment, matched without any lock.
#[derive(Debug, Default)]
pub struct WatchSnapshot {
    plain: Vec<Arc<PatternSet>>,
    relative: BaseTrie,
    /// The only directories whose changes the server wants; `None` for all.
    folders: Option<Arc<[PathBuf]>>,
}

impl WatchSnapshot {
    fn assemble<'a>(units: impl Iterator<Item = &'a Arc<RegistrationUnit>>) -> Self {
        let mut snapshot = Self::default();
        for unit in units {
            snapshot.plain.extend(unit.plain.clone());
            for (base, set) in &unit.relative {
                snapshot.relative.insert(base, Arc::clone(set));
            }
        }
        snapshot
    }

    /// Whether some watcher wants a `kind` change of `path`.
    pub fn matches(&self, path: &Path, kind: FileChangeKind) -> bool {
        if let Some(folders) = &self.folders
            && !folders.iter().any(|folder| path.starts_with(folder))
        {
            return false;
        }
        let mut hits = Vec::new();
        if !self.plain.is_empty() {
            let text = slashed(path);
            let candidate = Candidate::new(text.as_ref());
            if self
                .plain
                .iter()
                .any(|set| set.matches(&candidate, kind, &mut hits))
            {
                return true;
            }
        }
        !self.relative.is_empty() && self.relative.matches(path, kind, &mut hits)
    }
}

/// A registration id within [`MAX_REGISTRATION_ID_BYTES`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct RegistrationId(String);

impl RegistrationId {
    fn new(id: String) -> Option<Self> {
        (id.len() <= MAX_REGISTRATION_ID_BYTES).then_some(Self(id))
    }
}

/// One registration of watched-file watchers, as decoded from a request.
#[derive(Debug)]
struct WatcherRegistration {
    id: RegistrationId,
    watchers: Vec<FileSystemWatcher>,
}

/// The registrations of one request; reads
/// [`RegistrationCoverage::Truncated`] when one with an over-long id was
/// dropped.
#[derive(Debug)]
struct Decoded {
    registrations: Vec<WatcherRegistration>,
    coverage: RegistrationCoverage,
}

/// Whether every registration was recorded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RegistrationCoverage {
    /// Everything the server asked for is recorded.
    #[default]
    Complete,
    /// A bound cut some registrations or watchers off.
    Truncated,
}

/// Wakes the watcher when the set of connections that want events changes.
#[derive(Debug, Clone, Default)]
pub struct WatchSignal(Arc<Notify>);

impl WatchSignal {
    /// Wakes the watcher; a wake while nobody waits is remembered.
    pub fn raise(&self) {
        self.0.notify_one();
    }

    /// Resolves on the next wake.
    pub async fn raised(&self) {
        self.0.notified().await;
    }
}

#[derive(Debug, Default)]
struct RegistryState {
    registrations: BTreeMap<RegistrationId, Arc<RegistrationUnit>>,
    /// Assembled from `registrations` after every change to them.
    snapshot: Arc<WatchSnapshot>,
    coverage: RegistrationCoverage,
    closed: bool,
    /// Since when changes were missed because no watcher was left.
    lapsed: Option<SystemTime>,
    /// Whether a watcher was ever recorded; shared with the spawn history.
    registered: RegisteredFlag,
    /// The files as they were before the server started, until its first
    /// sweeps are done.
    baseline: Option<Arc<WatchBaseline>>,
    /// Restricts every snapshot, see [`WatchRegistry::with_folders`].
    folders: Option<Arc<[PathBuf]>>,
}

impl RegistryState {
    fn usage_by_id(&self) -> BTreeMap<RegistrationId, Usage> {
        self.registrations
            .iter()
            .map(|(id, unit)| (id.clone(), unit.usage))
            .collect()
    }

    fn publish(&mut self) {
        let mut snapshot = WatchSnapshot::assemble(self.registrations.values());
        snapshot.folders.clone_from(&self.folders);
        self.snapshot = Arc::new(snapshot);
    }

    /// Notes the lapse that begins when a change leaves no watcher behind.
    fn note_lapse(&mut self, had_watchers: bool) {
        if had_watchers && self.registrations.is_empty() {
            self.lapsed.get_or_insert_with(SystemTime::now);
        }
    }
}

/// What one `client/registerCapability` request changes.
struct RegistrationPlan {
    /// The new watchers of every touched id; `None` removes it.
    changes: BTreeMap<RegistrationId, Option<Vec<ParsedWatcher>>>,
    coverage: RegistrationCoverage,
}

impl RegistrationPlan {
    /// Applies the bounds to `registrations` in order, so a repeated id is
    /// replaced and only its last watchers are compiled. `usage` holds what
    /// each recorded id costs. Only watchers there is room for are parsed, at
    /// most [`MAX_PARSED_WATCHERS`] of them.
    fn new(
        mut usage: BTreeMap<RegistrationId, Usage>,
        registrations: Vec<WatcherRegistration>,
        parse: impl Fn(FileSystemWatcher) -> Result<Option<ParsedWatcher>, OverLong>,
    ) -> Self {
        let mut changes = BTreeMap::new();
        let mut coverage = RegistrationCoverage::Complete;
        let mut budget = MAX_PARSED_WATCHERS;
        for WatcherRegistration { id, watchers } in registrations {
            usage.remove(&id);
            changes.insert(id.clone(), None);
            if usage.len() >= MAX_REGISTRATIONS {
                coverage = RegistrationCoverage::Truncated;
                continue;
            }
            let room = MAX_WATCHERS.saturating_sub(usage.values().map(|used| used.watchers).sum());
            let mut bytes_room = MAX_TOTAL_GLOB_BYTES
                .saturating_sub(usage.values().map(|used| used.glob_bytes).sum());
            let admitted = room.min(budget);
            if watchers.len() > admitted {
                coverage = RegistrationCoverage::Truncated;
            }
            budget = budget.saturating_sub(watchers.len().min(admitted));
            let mut kept = Vec::new();
            let mut kept_bytes = 0_usize;
            for watcher in watchers.into_iter().take(admitted) {
                match parse(watcher) {
                    Ok(Some(watcher)) => {
                        let bytes = watcher.glob.glob().len();
                        if bytes > bytes_room {
                            coverage = RegistrationCoverage::Truncated;
                        } else {
                            bytes_room = bytes_room.saturating_sub(bytes);
                            kept_bytes = kept_bytes.saturating_add(bytes);
                            kept.push(watcher);
                        }
                    }
                    Ok(None) => {}
                    Err(OverLong) => coverage = RegistrationCoverage::Truncated,
                }
            }
            if !kept.is_empty() {
                usage.insert(
                    id.clone(),
                    Usage {
                        watchers: kept.len(),
                        glob_bytes: kept_bytes,
                    },
                );
                changes.insert(id, Some(kept));
            }
        }
        Self { changes, coverage }
    }
}

/// A request's change, decoded and not applied yet.
#[derive(Debug)]
enum Change {
    Register(Vec<WatcherRegistration>, RegistrationCoverage),
    Unregister(Vec<RegistrationId>),
}

impl Change {
    fn ids(&self) -> Vec<&RegistrationId> {
        match self {
            Self::Register(registrations, _) => {
                registrations.iter().map(|entry| &entry.id).collect()
            }
            Self::Unregister(ids) => ids.iter().collect(),
        }
    }

    /// What the decoded change holds in memory, in bytes, roughly.
    fn cost(&self) -> usize {
        match self {
            Self::Register(registrations, _) => registrations
                .iter()
                .map(|WatcherRegistration { id, watchers }| {
                    watchers
                        .iter()
                        .fold(ITEM_COST.saturating_add(id.0.len()), |total, watcher| {
                            let (glob, base) = watcher_text_bytes(watcher);
                            total
                                .saturating_add(ITEM_COST)
                                .saturating_add(glob)
                                .saturating_add(base)
                        })
                })
                .fold(0, usize::saturating_add),
            Self::Unregister(ids) => ids
                .iter()
                .map(|id| ITEM_COST.saturating_add(id.0.len()))
                .fold(0, usize::saturating_add),
        }
    }

    /// The change without the ids `later` names, and those ids.
    fn split(self, later: impl Fn(&RegistrationId) -> bool) -> (Self, HashSet<RegistrationId>) {
        let mut superseded = HashSet::new();
        let kept = match self {
            Self::Register(mut registrations, trimmed) => {
                registrations.retain(|entry| {
                    let kept = !later(&entry.id);
                    if !kept {
                        superseded.insert(entry.id.clone());
                    }
                    kept
                });
                Self::Register(registrations, trimmed)
            }
            Self::Unregister(mut ids) => {
                ids.retain(|id| {
                    let kept = !later(id);
                    if !kept {
                        superseded.insert(id.clone());
                    }
                    kept
                });
                Self::Unregister(ids)
            }
        };
        (kept, superseded)
    }
}

/// Cuts a decoded registration request down to what applying it could keep, so
/// a queued job holds little more than the compile's own limits. Reads
/// [`RegistrationCoverage::Truncated`] when a watcher was cut.
fn trimmed(decoded: Decoded) -> Change {
    let Decoded {
        mut registrations,
        mut coverage,
    } = decoded;
    let mut budget = MAX_PARSED_WATCHERS;
    let mut text_room = MAX_TRIMMED_TEXT;
    for WatcherRegistration { watchers, .. } in &mut registrations {
        let received = watchers.len();
        // One past the limit, so the plan still sees the registration as cut.
        watchers.truncate(budget.min(MAX_WATCHERS.saturating_add(1)));
        budget = budget.saturating_sub(watchers.len().min(MAX_WATCHERS));
        let mut bytes_room = MAX_TOTAL_GLOB_BYTES;
        watchers.retain(|watcher| {
            let (glob, base) = watcher_text_bytes(watcher);
            let text = glob.saturating_add(base);
            let kept = glob <= MAX_GLOB_BYTES
                && glob <= bytes_room
                && base <= MAX_QUEUED_BASE_BYTES
                && text <= text_room;
            if kept {
                bytes_room = bytes_room.saturating_sub(glob);
                text_room = text_room.saturating_sub(text);
            }
            kept
        });
        if watchers.len() < received {
            coverage = RegistrationCoverage::Truncated;
        }
        watchers.shrink_to_fit();
    }
    Change::Register(registrations, coverage)
}

/// The bytes of a watcher's glob and of its base URI.
fn watcher_text_bytes(watcher: &FileSystemWatcher) -> (usize, usize) {
    match &watcher.glob_pattern {
        GlobPattern::Pattern(glob) => (glob.len(), 0),
        GlobPattern::RelativePattern(relative) => {
            let base: &str = match &relative.base_uri {
                BaseUri::WorkspaceFolder(folder) => folder.uri.as_ref(),
                BaseUri::Uri(uri) => uri.as_ref(),
            };
            (relative.pattern.len(), base.len())
        }
    }
}

/// Where the answer to a deferred request goes once its change is installed.
#[derive(Debug)]
struct Reply {
    id: RequestId,
    commands: mpsc::Sender<ClientCommand>,
}

impl Reply {
    /// Queues the success answer on the client's command channel.
    fn send(self) {
        let outcome: Result<Value, JsonRpcError> = Ok(Value::Null);
        let command = ClientCommand::SendReply(JsonRpcReply::new(self.id, outcome.into()));
        match self.commands.try_send(command) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(command)) => {
                let commands = self.commands;
                if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    runtime.spawn(async move {
                        if commands.send(command).await.is_err() {
                            debug!("registration reply dropped: the connection ended");
                        }
                    });
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                debug!("registration reply dropped: the connection ended");
            }
        }
    }
}

/// A reply that waits for the later requests that replace its ids.
#[derive(Debug)]
struct Waiting {
    reply: Reply,
    ids: HashSet<RegistrationId>,
}

#[derive(Debug)]
struct Job {
    change: Change,
    reply: Option<Reply>,
    /// Charged against [`MAX_QUEUED_COST`] while the job waits.
    cost: usize,
}

/// Requests waiting to be applied, in arrival order.
#[derive(Debug, Default)]
struct Queue {
    jobs: VecDeque<Job>,
    /// How many queued jobs name each id.
    ids: HashMap<RegistrationId, usize>,
    /// The summed cost of `jobs`.
    cost: usize,
    /// Requests with a reply still to be sent.
    owed: usize,
    /// Whether a worker is applying the queue.
    draining: bool,
}

impl Queue {
    fn push(&mut self, job: Job) {
        for id in job.change.ids() {
            let count = self.ids.entry(id.clone()).or_default();
            *count = count.saturating_add(1);
        }
        self.cost = self.cost.saturating_add(job.cost);
        self.jobs.push_back(job);
    }

    fn pop(&mut self) -> Option<Job> {
        let job = self.jobs.pop_front()?;
        for id in job.change.ids() {
            if let Some(count) = self.ids.get_mut(id) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.ids.remove(id);
                }
            }
        }
        self.cost = self.cost.saturating_sub(job.cost);
        Some(job)
    }

    fn clear(&mut self) {
        self.jobs.clear();
        self.ids.clear();
        self.cost = 0;
        self.owed = 0;
    }
}

/// What a registry's readers, the reader loop and the worker share.
#[derive(Debug)]
struct Shared {
    roots: WorkspaceRoots,
    signal: WatchSignal,
    /// Held while the registrations change, so globs compile outside `state`.
    /// Never held across an `await`.
    changing: StdMutex<()>,
    state: StdMutex<RegistryState>,
    /// Never held while a change is applied, so queuing never waits for a compile.
    queue: StdMutex<Queue>,
}

/// What became of a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Applied {
    Done,
    /// The connection ended first.
    Closed,
}

/// Lets the next request start a worker if this one panicked.
struct DrainGuard<'a>(&'a StdMutex<Queue>);

impl Drop for DrainGuard<'_> {
    fn drop(&mut self) {
        // A normal exit already ended the turn; resetting again could clear a newer worker's.
        if std::thread::panicking() {
            lock_std(self.0).draining = false;
        }
    }
}

impl Shared {
    fn is_closed(&self) -> bool {
        lock_std(&self.state).closed
    }

    #[cfg(test)]
    fn next_job(&self) -> Option<Job> {
        lock_std(&self.queue).pop()
    }

    /// The next job, or `None` after ending the worker's turn atomically.
    fn next_job_or_finish(&self) -> Option<Job> {
        let mut queue = lock_std(&self.queue);
        let job = queue.pop();
        if job.is_none() {
            queue.draining = false;
        }
        job
    }

    #[cfg(test)]
    /// Applies every queued request, so a synchronous change keeps the order.
    fn apply_queued(&self, held: &MutexGuard<'_, ()>, joint: BuildSet) {
        let mut waiting = Vec::new();
        while let Some(job) = self.next_job() {
            self.run(held, joint, job, &mut waiting);
        }
        self.answer(
            waiting.into_iter().map(|waiting| waiting.reply),
            Applied::Done,
        );
    }

    fn drain(&self, joint: BuildSet) {
        let _turn = DrainGuard(&self.queue);
        let held = lock_std(&self.changing);
        let mut waiting = Vec::new();
        while let Some(job) = self.next_job_or_finish() {
            self.run(&held, joint, job, &mut waiting);
        }
        self.answer(
            waiting.into_iter().map(|waiting| waiting.reply),
            Applied::Done,
        );
    }

    /// Applies `job` without the ids a later queued request touches again, then
    /// answers every request whose ids are all installed now, in request order.
    fn run(
        &self,
        held: &MutexGuard<'_, ()>,
        joint: BuildSet,
        job: Job,
        waiting: &mut Vec<Waiting>,
    ) {
        let Job { change, reply, .. } = job;
        let (change, superseded) = {
            let queue = lock_std(&self.queue);
            change.split(|id| queue.ids.contains_key(id))
        };
        let installed: Vec<RegistrationId> = change.ids().into_iter().cloned().collect();
        let applied = if installed.is_empty() && !superseded.is_empty() {
            Applied::Done
        } else {
            self.apply(held, joint, change)
        };
        for pending in waiting.iter_mut() {
            for id in &installed {
                pending.ids.remove(id);
            }
        }
        waiting.extend(reply.map(|reply| Waiting {
            reply,
            ids: superseded,
        }));
        let (ready, rest): (Vec<_>, Vec<_>) = std::mem::take(waiting)
            .into_iter()
            .partition(|pending| pending.ids.is_empty());
        *waiting = rest;
        self.answer(ready.into_iter().map(|pending| pending.reply), applied);
    }

    /// Sends each reply of `replies` unless the connection ended.
    fn answer(&self, replies: impl IntoIterator<Item = Reply>, applied: Applied) {
        for reply in replies {
            {
                let mut queue = lock_std(&self.queue);
                queue.owed = queue.owed.saturating_sub(1);
            }
            if applied == Applied::Done && !self.is_closed() {
                reply.send();
            }
        }
    }

    fn apply(&self, _held: &MutexGuard<'_, ()>, joint: BuildSet, change: Change) -> Applied {
        match change {
            Change::Register(registrations, trimmed) => {
                self.apply_register(joint, registrations, trimmed)
            }
            Change::Unregister(ids) => self.apply_unregister(ids),
        }
    }

    fn apply_register(
        &self,
        joint: BuildSet,
        registrations: Vec<WatcherRegistration>,
        trimmed: RegistrationCoverage,
    ) -> Applied {
        if registrations.is_empty() && trimmed == RegistrationCoverage::Complete {
            return Applied::Done;
        }
        let (usage, existing) = {
            let state = lock_std(&self.state);
            if state.closed {
                return Applied::Closed;
            }
            (state.usage_by_id(), state.registrations.clone())
        };
        let plan =
            RegistrationPlan::new(usage, registrations, |watcher| self.parse_watcher(watcher));
        let mut units = Vec::new();
        for (id, watchers) in plan.changes {
            if self.is_closed() {
                return Applied::Closed;
            }
            let unit = watchers.and_then(|watchers| match existing.get(&id) {
                Some(old) if old.source == watchers => Some(Arc::clone(old)),
                _ => RegistrationUnit::compile(watchers, joint).map(Arc::new),
            });
            units.push((id, unit));
        }

        let mut state = lock_std(&self.state);
        if state.closed {
            return Applied::Closed;
        }
        let before = state.coverage;
        let had_watchers = !state.registrations.is_empty();
        for (id, unit) in units {
            match unit {
                Some(unit) => state.registrations.insert(id, unit),
                None => state.registrations.remove(&id),
            };
        }
        if [plan.coverage, trimmed].contains(&RegistrationCoverage::Truncated) {
            state.coverage = RegistrationCoverage::Truncated;
        }
        state.note_lapse(had_watchers);
        if !state.registrations.is_empty() {
            state.registered.store(true, Ordering::Release);
        }
        state.publish();
        let newly_truncated = before != state.coverage;
        drop(state);
        if newly_truncated {
            warn!("file watcher registrations exceed the limit; some are ignored");
        }
        self.signal.raise();
        Applied::Done
    }

    fn apply_unregister(&self, ids: Vec<RegistrationId>) -> Applied {
        let removed = {
            let mut state = lock_std(&self.state);
            let had_watchers = !state.registrations.is_empty();
            let mut removed = false;
            for id in ids {
                removed |= state.registrations.remove(&id).is_some();
            }
            state.note_lapse(had_watchers);
            if removed {
                state.publish();
            }
            removed
        };
        if removed {
            self.signal.raise();
        }
        Applied::Done
    }

    /// `Ok(None)` for a watcher that can never match.
    fn parse_watcher(&self, watcher: FileSystemWatcher) -> Result<Option<ParsedWatcher>, OverLong> {
        let Some(kinds) = watch_kinds(watcher.kind) else {
            return Ok(None);
        };
        let (base, glob) = match watcher.glob_pattern {
            GlobPattern::Pattern(glob) => (None, parse_glob(&glob)?),
            GlobPattern::RelativePattern(relative) => {
                let uri = match relative.base_uri {
                    BaseUri::WorkspaceFolder(folder) => folder.uri,
                    BaseUri::Uri(uri) => uri,
                };
                let base = uri_to_path(&uri)
                    .map(|path| lexically_normalize(&path))
                    .filter(|path| self.roots.admits_lexically(path));
                let glob = parse_glob(&relative.pattern)?;
                let Some(base) = base else {
                    return Ok(None);
                };
                (Some(BaseKey::of(&base)), glob)
            }
        };
        Ok(glob.map(|glob| ParsedWatcher { glob, base, kinds }))
    }
}

/// The watchers one connection's server registered.
#[derive(Debug)]
pub struct WatchRegistry {
    started: SystemTime,
    joint: BuildSet,
    shared: Arc<Shared>,
}

impl WatchRegistry {
    /// An empty registry for a connection starting now, whose relative bases
    /// must lie under `roots`.
    pub fn new(roots: WorkspaceRoots, signal: WatchSignal) -> Self {
        Self {
            started: SystemTime::now(),
            joint: build_set,
            shared: Arc::new(Shared {
                roots,
                signal,
                changing: StdMutex::default(),
                state: StdMutex::default(),
                queue: StdMutex::default(),
            }),
        }
    }

    #[cfg(test)]
    /// Records the watched-file registrations of a `client/registerCapability`
    /// request; other methods are ignored. Past a bound the rest is dropped
    /// and the coverage reads [`RegistrationCoverage::Truncated`]; a glob that
    /// does not compile is skipped. Compiles on the calling thread, after any
    /// request queued by `register_deferred`, and installs the result before
    /// returning.
    ///
    /// # Errors
    ///
    /// `-32602` when the params or the options of a watched-file registration
    /// do not decode; nothing is recorded then.
    pub fn register(&self, params: Option<&Value>) -> Result<(), JsonRpcError> {
        let Decoded {
            registrations,
            coverage,
        } = decode_registrations(params)?;
        self.apply_now(Change::Register(registrations, coverage));
        Ok(())
    }

    #[cfg(test)]
    /// Drops the registrations a `client/unregisterCapability` request names;
    /// an unknown id changes nothing. Installs the result before returning.
    ///
    /// # Errors
    ///
    /// `-32602` when the params do not decode.
    pub fn unregister(&self, params: Option<&Value>) -> Result<(), JsonRpcError> {
        self.apply_now(Change::Unregister(decode_unregistrations(params)?));
        Ok(())
    }

    /// Records a `client/registerCapability` request without compiling on the
    /// caller: globs compile on the blocking pool in request order, and request
    /// `id` is answered through `commands` only after a snapshot holding its
    /// effect is installed.
    ///
    /// # Errors
    ///
    /// `-32602` when the params do not decode, and `-32603` when
    /// [`MAX_OWED_REPLIES`] replies are already owed or the queued requests
    /// hold [`MAX_QUEUED_COST`] bytes; the caller answers at once then, and
    /// nothing is queued.
    pub(crate) fn register_deferred(
        &self,
        params: Option<&Value>,
        id: RequestId,
        commands: &mpsc::Sender<ClientCommand>,
    ) -> Result<(), JsonRpcError> {
        let decoded = decode_registrations(params)?;
        self.defer(trimmed(decoded), id, commands)
    }

    /// The deferred form of an unregistration; see [`Self::register_deferred`].
    ///
    /// # Errors
    ///
    /// As [`Self::register_deferred`].
    pub(crate) fn unregister_deferred(
        &self,
        params: Option<&Value>,
        id: RequestId,
        commands: &mpsc::Sender<ClientCommand>,
    ) -> Result<(), JsonRpcError> {
        let ids = decode_unregistrations(params)?;
        self.defer(Change::Unregister(ids), id, commands)
    }

    #[cfg(test)]
    fn apply_now(&self, change: Change) {
        let held = lock_std(&self.shared.changing);
        self.shared.apply_queued(&held, self.joint);
        self.shared.apply(&held, self.joint, change);
    }

    fn defer(
        &self,
        change: Change,
        id: RequestId,
        commands: &mpsc::Sender<ClientCommand>,
    ) -> Result<(), JsonRpcError> {
        let cost = change.cost();
        let start_worker = {
            let mut queue = lock_std(&self.shared.queue);
            if queue.owed >= MAX_OWED_REPLIES || queue.cost.saturating_add(cost) > MAX_QUEUED_COST {
                debug!("registration request refused: the queue is full");
                return Err(JsonRpcError::new(
                    ErrorCodes::InternalError,
                    "too many registration requests are pending",
                ));
            }
            queue.owed = queue.owed.saturating_add(1);
            queue.push(Job {
                change,
                reply: Some(Reply {
                    id,
                    commands: commands.clone(),
                }),
                cost,
            });
            !std::mem::replace(&mut queue.draining, true)
        };
        if start_worker {
            let shared = Arc::clone(&self.shared);
            let joint = self.joint;
            drop(tokio::spawn(async move {
                let drained =
                    on_blocking_pool(BackgroundTask::FileWatch, move || shared.drain(joint)).await;
                if drained.is_err() {
                    debug!("registration queue abandoned: the runtime is shutting down");
                }
            }));
        }
        Ok(())
    }

    /// Forgets everything and ignores later registrations; the connection ended.
    pub fn close(&self) {
        {
            let mut state = lock_std(&self.shared.state);
            state.closed = true;
            state.registrations.clear();
            state.publish();
        }
        {
            lock_std(&self.shared.queue).clear();
        }
        self.shared.signal.raise();
    }

    /// Whether no watcher is recorded.
    pub fn is_empty(&self) -> bool {
        lock_std(&self.shared.state).registrations.is_empty()
    }

    /// Whether everything asked for is recorded.
    #[cfg(test)]
    pub fn coverage(&self) -> RegistrationCoverage {
        lock_std(&self.shared.state).coverage
    }

    /// Since when the server had no watcher left, once per lapse; asked when
    /// it watches again.
    pub fn take_lapse(&self) -> Option<SystemTime> {
        lock_std(&self.shared.state).lapsed.take()
    }

    /// This registry wanting only the changes under `folders`, for a server
    /// that serves part of the workspace.
    #[must_use]
    pub(crate) fn with_folders(self, folders: Vec<PathBuf>) -> Self {
        lock_std(&self.shared.state).folders = Some(folders.into());
        self
    }

    /// This registry reporting its first registration through `flag`.
    #[must_use]
    pub fn with_registered_flag(self, flag: RegisteredFlag) -> Self {
        lock_std(&self.shared.state).registered = flag;
        self
    }

    /// This registry holding `baseline` until [`Self::drop_baseline`] or its
    /// time to live.
    #[must_use]
    pub fn with_baseline(self, baseline: WatchBaseline) -> Self {
        lock_std(&self.shared.state).baseline = Some(Arc::new(baseline));
        self
    }

    /// The baseline, while the first sweeps may still use it.
    pub fn baseline(&self) -> Option<Arc<WatchBaseline>> {
        lock_std(&self.shared.state).baseline.clone()
    }

    /// Forgets the baseline: later sweeps send what they find as usual.
    pub fn drop_baseline(&self) {
        lock_std(&self.shared.state).baseline = None;
    }

    /// Drops the baseline after [`BASELINE_TTL`] unless the registry is gone
    /// by then; needs a runtime.
    pub fn expire_baseline(self: &Arc<Self>) {
        let registry = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(BASELINE_TTL).await;
            if let Some(registry) = registry.upgrade() {
                registry.drop_baseline();
            }
        });
    }

    /// When the connection started.
    pub const fn started(&self) -> SystemTime {
        self.started
    }

    /// The watchers recorded now, to match changes against.
    pub fn snapshot(&self) -> Arc<WatchSnapshot> {
        Arc::clone(&lock_std(&self.shared.state).snapshot)
    }
}

/// A glob past [`MAX_GLOB_BYTES`].
struct OverLong;

/// `Ok(None)` for a glob that does not parse.
fn parse_glob(glob: &str) -> Result<Option<Glob>, OverLong> {
    if glob.len() > MAX_GLOB_BYTES {
        return Err(OverLong);
    }
    let glob = if cfg!(windows) {
        glob.replace('\\', "/")
    } else {
        glob.to_owned()
    };
    Ok(GlobBuilder::new(&glob)
        .literal_separator(true)
        .backslash_escape(false)
        .case_insensitive(CASE_INSENSITIVE)
        .build()
        .ok())
}

fn invalid_params() -> JsonRpcError {
    JsonRpcError::new(ErrorCodes::InvalidParams, "invalid registration params")
}

fn decode<T: serde::de::DeserializeOwned>(params: Option<&Value>) -> Result<T, JsonRpcError> {
    params
        .and_then(|params| T::deserialize(params).ok())
        .ok_or_else(invalid_params)
}

fn decode_registrations(params: Option<&Value>) -> Result<Decoded, JsonRpcError> {
    let RegistrationParams { registrations } = decode(params)?;
    let mut decoded = Decoded {
        registrations: Vec::new(),
        coverage: RegistrationCoverage::Complete,
    };
    for registration in registrations
        .into_iter()
        .filter(|registration| registration.method == DID_CHANGE_WATCHED_FILES)
    {
        let options = decode_options(&registration)?;
        match RegistrationId::new(registration.id) {
            Some(id) => decoded.registrations.push(WatcherRegistration {
                id,
                watchers: options.watchers,
            }),
            None => decoded.coverage = RegistrationCoverage::Truncated,
        }
    }
    Ok(decoded)
}

/// The ids a request unregisters; an over-long one was never recorded.
fn decode_unregistrations(params: Option<&Value>) -> Result<Vec<RegistrationId>, JsonRpcError> {
    let UnregistrationParams { unregisterations } = decode(params)?;
    Ok(unregisterations
        .into_iter()
        .filter_map(|entry| RegistrationId::new(entry.id))
        .collect())
}

fn decode_options(
    registration: &Registration,
) -> Result<DidChangeWatchedFilesRegistrationOptions, JsonRpcError> {
    registration
        .register_options
        .as_ref()
        .and_then(|options| DidChangeWatchedFilesRegistrationOptions::deserialize(options).ok())
        .ok_or_else(invalid_params)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use globset::GlobMatcher;
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;
    use crate::config::ServerCommand;
    use crate::lsp::lifecycle::SpawnTrust;
    use crate::lsp::vetting::UntrustedVetting;

    fn root() -> PathBuf {
        PathBuf::from(if cfg!(windows) { "C:\\ws" } else { "/ws" })
    }

    fn registry() -> WatchRegistry {
        WatchRegistry::new(
            WorkspaceRoots::for_test(vec![root()], Vec::new()),
            WatchSignal::default(),
        )
    }

    fn registration(id: &str, globs: &[Value]) -> Value {
        let watchers: Vec<Value> = globs
            .iter()
            .map(|glob| json!({"globPattern": glob}))
            .collect();
        json!({"registrations": [{
            "id": id,
            "method": DID_CHANGE_WATCHED_FILES,
            "registerOptions": {"watchers": watchers},
        }]})
    }

    /// A server that serves part of the workspace hears only of that part.
    #[test]
    fn a_registry_limited_to_folders_matches_only_below_them() {
        let registry = registry().with_folders(vec![root().join("app"), root().join("lib")]);
        registry
            .register(Some(&registration("a", &[json!("**/*.fk")])))
            .unwrap();
        let snapshot = registry.snapshot();
        let matches = |path: PathBuf| snapshot.matches(&path, FileChangeKind::Changed);

        assert!(matches(root().join("app/a.fk")));
        assert!(matches(root().join("lib/b.fk")));
        assert!(!matches(root().join("other/c.fk")));
        assert!(!matches(root().join("d.fk")));
    }

    fn changed(registry: &WatchRegistry, name: &str) -> bool {
        registry
            .snapshot()
            .matches(&root().join(name), FileChangeKind::Changed)
    }

    #[test]
    fn rust_analyzer_is_not_offered_watching_unless_asked() {
        let trusted = SpawnTrust::Trusted;
        let stem = CommandStem::of("/usr/bin/rust-analyzer");
        let other = CommandStem::of("pyright-langserver");
        let expected = if SUPPORTED_PLATFORM {
            FileWatching::Enabled
        } else {
            FileWatching::Disabled
        };

        assert_eq!(
            FileWatching::resolve(&trusted, None, &stem),
            FileWatching::Disabled
        );
        assert_eq!(
            FileWatching::resolve(&trusted, Some(ClientFileWatching::Enabled), &stem),
            expected
        );
        assert_eq!(FileWatching::resolve(&trusted, None, &other), expected);
        assert_eq!(
            FileWatching::resolve(&trusted, Some(ClientFileWatching::Disabled), &other),
            FileWatching::Disabled
        );
    }

    #[test]
    fn plain_and_relative_globs_select_files() {
        let registry = registry();
        let base = crate::bridge::try_path_to_uri(&root()).unwrap();

        registry
            .register(Some(&registration("a", &[json!("**/*.fk")])))
            .unwrap();
        registry
            .register(Some(&registration(
                "b",
                &[json!({"baseUri": base.as_ref(), "pattern": "*.{go,mod}"})],
            )))
            .unwrap();

        assert!(changed(&registry, "a.fk"));
        assert!(changed(&registry, "deep/er/a.fk"));
        assert!(changed(&registry, "go.mod"));
        assert!(!changed(&registry, "deep/go.mod"));
        assert!(!changed(&registry, "a.txt"));
    }

    #[test]
    fn a_base_outside_the_roots_never_matches() {
        let registry = registry();
        let outside = crate::bridge::try_path_to_uri(root().parent().unwrap()).unwrap();

        registry
            .register(Some(&registration(
                "a",
                &[json!({"baseUri": outside.as_ref(), "pattern": "**/*"})],
            )))
            .unwrap();

        assert!(registry.is_empty());
        assert!(!changed(&registry, "a.fk"));
    }

    #[test]
    fn an_untrusted_workspace_is_never_watched() {
        let untrusted = SpawnTrust::Untrusted(UntrustedVetting::new(
            WorkspaceRoots::default(),
            ServerCommand::from_static("pyright-langserver"),
            crate::config::ServerId::from_static("python"),
        ));
        let stem = CommandStem::of("pyright-langserver");

        for key in [None, Some(ClientFileWatching::Enabled)] {
            assert_eq!(
                FileWatching::resolve(&untrusted, key, &stem),
                FileWatching::Disabled
            );
        }
    }

    #[test]
    fn a_relative_base_does_not_select_its_siblings() {
        let registry = registry();
        let base = crate::bridge::try_path_to_uri(&root().join("sub")).unwrap();

        registry
            .register(Some(&registration(
                "a",
                &[json!({"baseUri": base.as_ref(), "pattern": "**/*"})],
            )))
            .unwrap();

        assert!(changed(&registry, "sub/a.fk"));
        assert!(!changed(&registry, "other/a.fk"));
        assert!(!changed(&registry, "subway/a.fk"));
        assert!(!changed(&registry, "a.fk"));
    }

    #[test]
    fn every_bound_admits_its_exact_value() {
        let registry = registry();
        let glob = format!("{}*", "a".repeat(MAX_GLOB_BYTES - 1));
        let id = "i".repeat(MAX_REGISTRATION_ID_BYTES);
        registry
            .register(Some(&registration(&id, &[json!(glob)])))
            .unwrap();
        for index in 1..MAX_REGISTRATIONS {
            registry
                .register(Some(&registration(&index.to_string(), &[json!("**/*")])))
                .unwrap();
        }
        assert_eq!(registry.coverage(), RegistrationCoverage::Complete);

        let long = "i".repeat(MAX_REGISTRATION_ID_BYTES + 1);
        let registry = self::registry();
        registry
            .register(Some(&registration(&long, &[json!("**/*")])))
            .unwrap();
        assert_eq!(registry.coverage(), RegistrationCoverage::Truncated);
        assert!(registry.is_empty());
    }

    #[test]
    fn the_watcher_bound_counts_every_registration_and_warns_once() {
        use tracing_subscriber::layer::SubscriberExt as _;

        let captured = crate::test_lsp::CapturedLogs::default();
        let subscriber = tracing_subscriber::registry().with(captured.clone());
        let _logging = tracing::subscriber::set_default(subscriber);
        let registry = registry();
        let filler = vec![json!("**/*.fill"); MAX_WATCHERS - 1];
        registry
            .register(Some(&registration("a", &filler)))
            .unwrap();
        registry
            .register(Some(&registration("b", &[json!("**/*.one")])))
            .unwrap();
        assert_eq!(registry.coverage(), RegistrationCoverage::Complete);

        for glob in ["**/*.two", "**/*.three"] {
            registry
                .register(Some(&registration("c", &[json!(glob)])))
                .unwrap();
        }

        assert_eq!(registry.coverage(), RegistrationCoverage::Truncated);
        assert!(changed(&registry, "x.one"));
        assert!(!changed(&registry, "x.two"));
        let warnings = captured
            .messages()
            .into_iter()
            .filter(|message| message.contains("exceed the limit"))
            .count();
        assert_eq!(warnings, 1);
    }

    #[test]
    fn a_watch_kind_filters_the_changes() {
        let registry = registry();

        registry
            .register(Some(&json!({"registrations": [{
                "id": "a",
                "method": DID_CHANGE_WATCHED_FILES,
                "registerOptions": {"watchers": [{"globPattern": "**/*", "kind": 4}]},
            }]})))
            .unwrap();

        assert!(!changed(&registry, "a.fk"));
        assert!(
            registry
                .snapshot()
                .matches(&root().join("a.fk"), FileChangeKind::Deleted)
        );
    }

    #[test]
    fn the_same_id_replaces_and_an_unknown_unregister_changes_nothing() {
        let registry = registry();
        registry
            .register(Some(&registration("a", &[json!("**/*.fk")])))
            .unwrap();
        registry
            .register(Some(&registration("a", &[json!("**/*.sl")])))
            .unwrap();

        assert!(!changed(&registry, "a.fk"));
        assert!(changed(&registry, "a.sl"));

        let unregister = |id: &str| json!({"unregisterations": [{"id": id, "method": DID_CHANGE_WATCHED_FILES}]});
        registry.unregister(Some(&unregister("nope"))).unwrap();
        assert!(changed(&registry, "a.sl"));
        registry.unregister(Some(&unregister("a"))).unwrap();
        assert!(registry.is_empty());
    }

    #[test]
    fn over_bound_registrations_are_truncated_and_accepted() {
        let registry = registry();
        let globs = vec![json!("**/*.fk"); MAX_WATCHERS + 1];

        registry.register(Some(&registration("a", &globs))).unwrap();
        assert_eq!(registry.coverage(), RegistrationCoverage::Truncated);
        assert!(changed(&registry, "a.fk"));

        let registry = self::registry();
        for id in 0..=MAX_REGISTRATIONS {
            registry
                .register(Some(&registration(&id.to_string(), &[json!("**/*")])))
                .unwrap();
        }
        assert_eq!(registry.coverage(), RegistrationCoverage::Truncated);

        let registry = self::registry();
        let long = json!("a".repeat(MAX_GLOB_BYTES + 1));
        registry
            .register(Some(&registration("a", &[long, json!("**/*.fk")])))
            .unwrap();
        assert_eq!(registry.coverage(), RegistrationCoverage::Truncated);
        assert!(changed(&registry, "a.fk"));
    }

    #[test]
    fn undecodable_params_are_refused_and_other_methods_ignored() {
        let registry = registry();

        for params in [
            None,
            Some(json!({"registrations": 5})),
            Some(json!({"registrations": [{"id": "a", "method": DID_CHANGE_WATCHED_FILES}]})),
        ] {
            let error = registry.register(params.as_ref()).unwrap_err();
            assert_eq!(error.code, -32602, "{params:?}");
        }
        registry
            .register(Some(&json!({"registrations": [
                {"id": "a", "method": "textDocument/formatting"},
            ]})))
            .unwrap();
        assert!(registry.is_empty());
    }

    #[test]
    fn a_closed_registry_records_nothing() {
        let registry = registry();
        registry.close();

        registry
            .register(Some(&registration("a", &[json!("**/*")])))
            .unwrap();

        assert!(registry.is_empty());
    }

    /// One generated watcher, kept to compute the expected answer.
    #[derive(Debug, Clone)]
    struct Spec {
        base: Option<Vec<&'static str>>,
        glob: &'static str,
        kinds: u8,
    }

    impl Spec {
        fn json(&self) -> Value {
            let relative = |segments: &Vec<&str>| {
                let base = crate::bridge::try_path_to_uri(&below_root(segments)).unwrap();
                json!({"baseUri": base.as_ref(), "pattern": self.glob})
            };
            let glob = self
                .base
                .as_ref()
                .map_or_else(|| json!(self.glob), relative);
            json!({"globPattern": glob, "kind": self.kinds})
        }

        fn matcher(&self) -> GlobMatcher {
            parse_glob(self.glob)
                .ok()
                .flatten()
                .unwrap()
                .compile_matcher()
        }

        /// The per-watcher semantics a snapshot must reproduce.
        fn matches(&self, matcher: &GlobMatcher, path: &Path, kind: FileChangeKind) -> bool {
            let mut rest = path.components();
            if let Some(segments) = &self.base {
                let below = below_root(segments).components().all(|expected| {
                    rest.next().is_some_and(|actual| {
                        if CASE_INSENSITIVE {
                            actual
                                .as_os_str()
                                .eq_ignore_ascii_case(expected.as_os_str())
                        } else {
                            actual == expected
                        }
                    })
                });
                if !below {
                    return false;
                }
            }
            u32::from(self.kinds) & kind.bit() != 0
                && matcher.is_match(slashed(rest.as_path()).as_ref())
        }
    }

    fn below_root(segments: &[&str]) -> PathBuf {
        segments
            .iter()
            .fold(root(), |path, segment| path.join(segment))
    }

    fn segments(count: std::ops::Range<usize>) -> impl Strategy<Value = Vec<&'static str>> {
        let segment = proptest::sample::select(vec!["a", "A", "b", "src", "x.rs", "y.TS", "é.rs"]);
        proptest::collection::vec(segment, count)
    }

    fn spec() -> impl Strategy<Value = Spec> {
        let glob = proptest::sample::select(vec![
            "**/*.rs",
            "**/*.ts",
            "*",
            "**",
            "**/*",
            "a/*",
            "**/a/**",
            "{a,b}/**",
            "[ab]/**",
            "**/x.rs",
            "src/**/*.{rs,ts}",
            if cfg!(windows) {
                "C:/ws/**/*.rs"
            } else {
                "/ws/**/*.rs"
            },
        ]);
        (proptest::option::of(segments(0..3)), glob, 1_u8..=7)
            .prop_map(|(base, glob, kinds)| Spec { base, glob, kinds })
    }

    fn call(registrations: &[(u8, Vec<Spec>)]) -> Value {
        let registrations: Vec<Value> = registrations
            .iter()
            .map(|(id, specs)| {
                let watchers: Vec<Value> = specs.iter().map(Spec::json).collect();
                json!({
                    "id": id.to_string(),
                    "method": DID_CHANGE_WATCHED_FILES,
                    "registerOptions": {"watchers": watchers},
                })
            })
            .collect();
        json!({"registrations": registrations})
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn a_snapshot_answers_like_each_watcher_alone(
            calls in proptest::collection::vec(
                proptest::collection::vec(
                    (0_u8..4, proptest::collection::vec(spec(), 0..6)),
                    1..4,
                ),
                1..4,
            ),
            paths in proptest::collection::vec(segments(0..5), 1..24),
        ) {
            let joint = registry();
            let mut per_watcher = registry();
            per_watcher.joint = |_| None;
            let mut expected = BTreeMap::new();
            for registrations in &calls {
                let params = call(registrations);
                joint.register(Some(&params)).unwrap();
                per_watcher.register(Some(&params)).unwrap();
                expected.extend(registrations.iter().cloned());
            }

            let expected: Vec<(Spec, GlobMatcher)> = expected
                .into_values()
                .flatten()
                .map(|spec: Spec| {
                    let matcher = spec.matcher();
                    (spec, matcher)
                })
                .collect();

            for path in paths.iter().map(|segments| below_root(segments)) {
                for kind in [
                    FileChangeKind::Created,
                    FileChangeKind::Changed,
                    FileChangeKind::Deleted,
                ] {
                    let wanted = expected
                        .iter()
                        .any(|(spec, matcher)| spec.matches(matcher, &path, kind));
                    for registry in [&joint, &per_watcher] {
                        prop_assert_eq!(
                            registry.snapshot().matches(&path, kind),
                            wanted,
                            "{:?} {:?}",
                            path,
                            kind
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_relative_base_follows_the_case_rule() {
        let registry = registry();
        let base = crate::bridge::try_path_to_uri(&root().join("Sub")).unwrap();

        registry
            .register(Some(&registration(
                "a",
                &[json!({"baseUri": base.as_ref(), "pattern": "*"})],
            )))
            .unwrap();

        assert!(changed(&registry, "Sub/a.fk"));
        assert_eq!(changed(&registry, "sub/a.fk"), CASE_INSENSITIVE);
    }

    #[test]
    fn a_repeated_id_in_one_call_is_bounded_in_order() {
        let registry = registry();
        let entry = |id: &str, globs: &[Value]| registration(id, globs)["registrations"][0].clone();
        let full = vec![json!("**/*.full"); MAX_WATCHERS];

        registry
            .register(Some(&json!({"registrations": [
                entry("a", &full),
                entry("b", &[json!("**/*.b")]),
                entry("a", &[json!("**/*.last")]),
                entry("c", &[json!("**/*.c")]),
            ]})))
            .unwrap();

        assert_eq!(registry.coverage(), RegistrationCoverage::Truncated);
        for (name, wanted) in [
            ("x.full", false),
            ("x.b", false),
            ("x.last", true),
            ("x.c", true),
        ] {
            assert_eq!(changed(&registry, name), wanted, "{name}");
        }
        assert_eq!(
            lock_std(&registry.shared.state)
                .usage_by_id()
                .values()
                .map(|used| used.watchers)
                .sum::<usize>(),
            2
        );

        let registry = self::registry();
        for id in 0..MAX_REGISTRATIONS {
            registry
                .register(Some(&registration(&id.to_string(), &[json!("**/*.old")])))
                .unwrap();
        }
        registry
            .register(Some(&json!({"registrations": [
                entry("0", &[json!("**/*.new")]),
                entry("over", &[json!("**/*.over")]),
            ]})))
            .unwrap();

        assert_eq!(registry.coverage(), RegistrationCoverage::Truncated);
        assert!(changed(&registry, "x.new"));
        assert!(!changed(&registry, "x.over"));
    }

    #[test]
    fn a_request_parses_a_bounded_number_of_watchers() {
        let registry = registry();
        let entry = |globs: &[Value]| registration("a", globs)["registrations"][0].clone();
        let full = vec![json!("**/*.full"); MAX_WATCHERS];
        let late = [json!("**/*.late")];

        registry
            .register(Some(&json!({"registrations": [
                entry(&full),
                entry(&full),
                entry(&late),
            ]})))
            .unwrap();

        assert_eq!(registry.coverage(), RegistrationCoverage::Truncated);
        assert!(registry.is_empty());

        registry.register(Some(&registration("a", &late))).unwrap();
        assert!(changed(&registry, "x.late"));
    }

    #[test]
    fn the_parse_bound_admits_its_exact_value() {
        let entry = |globs: &[Value]| registration("a", globs)["registrations"][0].clone();
        let full = entry(&vec![json!("**/*.full"); MAX_WATCHERS]);
        let one = entry(&[json!("**/*.one")]);
        assert_eq!(MAX_PARSED_WATCHERS, 1024);

        for (entries, expected) in [
            (vec![&full, &full], RegistrationCoverage::Complete),
            (vec![&full, &full, &one], RegistrationCoverage::Truncated),
        ] {
            let registry = registry();
            registry
                .register(Some(&json!({ "registrations": entries })))
                .unwrap();
            assert_eq!(registry.coverage(), expected);
        }
    }

    #[test]
    fn a_registration_that_leaves_no_watcher_is_a_lapse() {
        let registry = registry();
        registry.register(Some(&registration("a", &[]))).unwrap();
        assert_eq!(registry.take_lapse(), None);

        registry
            .register(Some(&registration("a", &[json!("**/*")])))
            .unwrap();
        registry.register(Some(&registration("a", &[]))).unwrap();

        assert!(registry.take_lapse().is_some());
    }

    #[test]
    fn closing_empties_the_snapshot() {
        let registry = registry();
        registry
            .register(Some(&registration("a", &[json!("**/*")])))
            .unwrap();
        assert!(changed(&registry, "a.fk"));

        registry.close();

        assert!(!changed(&registry, "a.fk"));
    }

    #[test]
    fn a_taken_snapshot_does_not_change() {
        let registry = registry();
        let path = root().join("a.fk");
        let matches = |snapshot: &WatchSnapshot| snapshot.matches(&path, FileChangeKind::Changed);
        let empty = registry.snapshot();
        registry
            .register(Some(&registration("a", &[json!("**/*.fk")])))
            .unwrap();
        let registered = registry.snapshot();

        registry
            .unregister(Some(
                &json!({"unregisterations": [{"id": "a", "method": DID_CHANGE_WATCHED_FILES}]}),
            ))
            .unwrap();

        assert!(!matches(&empty));
        assert!(matches(&registered));
        assert!(!matches(&registry.snapshot()));
    }

    #[test]
    fn a_close_during_compilation_wins() {
        static COMPILING: Barrier = Barrier::new(2);
        static CLOSED: Barrier = Barrier::new(2);
        let mut registry = registry();
        registry.joint = |globs| {
            COMPILING.wait();
            CLOSED.wait();
            build_set(globs)
        };

        std::thread::scope(|scope| {
            let registering =
                scope.spawn(|| registry.register(Some(&registration("a", &[json!("**/*")]))));
            COMPILING.wait();
            // Neither call may wait for the compilation to finish.
            let early = changed(&registry, "a.fk");
            registry.close();
            // Asserting before this would leave the other thread waiting.
            CLOSED.wait();
            assert!(!early);
            registering.join().unwrap().unwrap();
        });

        assert!(registry.is_empty());
        assert!(!changed(&registry, "a.fk"));
    }

    #[test]
    fn identical_re_registrations_compile_once() {
        static COMPILES: AtomicUsize = AtomicUsize::new(0);
        let mut registry = registry();
        registry.joint = |globs| {
            COMPILES.fetch_add(1, Ordering::SeqCst);
            build_set(globs)
        };
        let params = registration("a", &[json!("**/*.fk"), json!("src/*.sl")]);

        for _ in 0..8 {
            registry.register(Some(&params)).unwrap();
        }

        assert_eq!(COMPILES.load(Ordering::SeqCst), 1);
        assert!(changed(&registry, "x.fk"));
    }

    #[test]
    fn the_glob_byte_budget_admits_its_exact_value() {
        let exact = MAX_TOTAL_GLOB_BYTES / MAX_GLOB_BYTES;
        let glob = format!("{}*", "a".repeat(MAX_GLOB_BYTES - 1));
        let usage = |registry: &WatchRegistry| {
            lock_std(&registry.shared.state)
                .usage_by_id()
                .values()
                .map(|used| used.watchers)
                .sum::<usize>()
        };

        let registry = registry();
        registry
            .register(Some(&registration("a", &vec![json!(glob); exact])))
            .unwrap();
        assert_eq!(registry.coverage(), RegistrationCoverage::Complete);
        assert_eq!(usage(&registry), exact);

        registry
            .register(Some(&registration("b", &[json!("**/*.one")])))
            .unwrap();
        assert_eq!(registry.coverage(), RegistrationCoverage::Truncated);
        assert_eq!(usage(&registry), exact);
    }

    #[test]
    fn a_relative_base_matches_a_deep_path() {
        let registry = registry();
        let base = crate::bridge::try_path_to_uri(&root().join("a")).unwrap();
        registry
            .register(Some(&registration(
                "a",
                &[json!({"baseUri": base.as_ref(), "pattern": "**/*.rs"})],
            )))
            .unwrap();
        let deep = |top: &str| {
            let mut path = root().join(top);
            path.extend(std::iter::repeat_n("d", 2000));
            path.join("x.rs")
        };
        let snapshot = registry.snapshot();

        assert!(snapshot.matches(&deep("a"), FileChangeKind::Changed));
        assert!(!snapshot.matches(&deep("b"), FileChangeKind::Changed));
    }

    #[test]
    fn a_registration_whose_globs_all_fail_is_removed_and_a_lapse() {
        let registry = registry();
        registry
            .register(Some(&registration("a", &[json!("**/*")])))
            .unwrap();

        registry
            .register(Some(&registration("a", &[json!("[")])))
            .unwrap();

        assert!(registry.is_empty());
        assert!(registry.take_lapse().is_some());
    }

    #[tokio::test]
    async fn owed_replies_are_bounded_and_answered_after_the_queue_runs() {
        let registry = registry();
        let (commands, mut sent) = mpsc::channel(MAX_OWED_REPLIES + 1);
        let blocked = lock_std(&registry.shared.changing);

        for number in 0..MAX_OWED_REPLIES {
            registry
                .register_deferred(
                    Some(&registration("w", &[json!("**/*.go")])),
                    RequestId::Number(i64::try_from(number).unwrap()),
                    &commands,
                )
                .unwrap();
        }
        let refused = registry
            .register_deferred(
                Some(&registration("w", &[json!("**/*.go")])),
                RequestId::Number(-1),
                &commands,
            )
            .unwrap_err();
        drop(blocked);

        assert_eq!(refused.code, -32603);
        for _ in 0..MAX_OWED_REPLIES {
            assert!(sent.recv().await.is_some());
        }
        assert!(changed(&registry, "x.go"));
    }

    #[tokio::test]
    async fn superseded_requests_of_one_id_compile_once_and_answer_after_the_last() {
        static COMPILES: AtomicUsize = AtomicUsize::new(0);
        let mut registry = registry();
        registry.joint = |globs| {
            COMPILES.fetch_add(1, Ordering::SeqCst);
            build_set(globs)
        };
        let (commands, mut sent) = mpsc::channel(8);
        let blocked = lock_std(&registry.shared.changing);

        for (number, glob) in [(1, "**/*.a1"), (2, "**/*.a2"), (3, "**/*.a3")] {
            registry
                .register_deferred(
                    Some(&registration("a", &[json!(glob)])),
                    RequestId::Number(number),
                    &commands,
                )
                .unwrap();
        }
        drop(blocked);

        for _ in 0..3 {
            assert!(sent.recv().await.is_some());
            assert!(changed(&registry, "x.a3"));
        }
        assert_eq!(COMPILES.load(Ordering::SeqCst), 1);
        assert!(!changed(&registry, "x.a1"));
    }

    #[tokio::test]
    async fn requests_over_the_queue_budget_are_refused_and_the_budget_frees_up() {
        let registry = registry();
        let (commands, mut sent) = mpsc::channel(8);
        let id = "i".repeat(MAX_REGISTRATION_ID_BYTES);
        let entry = json!({"id": id, "method": DID_CHANGE_WATCHED_FILES});
        let count = MAX_QUEUED_COST / MAX_REGISTRATION_ID_BYTES;
        let huge = json!({"unregisterations": vec![entry; count]});

        let refused = registry
            .unregister_deferred(Some(&huge), RequestId::Number(1), &commands)
            .unwrap_err();

        assert_eq!(refused.code, -32603);
        assert!(sent.try_recv().is_err());
        assert_eq!(lock_std(&registry.shared.queue).cost, 0);
        registry
            .register_deferred(
                Some(&registration("a", &[json!("**/*.go")])),
                RequestId::Number(2),
                &commands,
            )
            .unwrap();
        assert!(sent.recv().await.is_some());
        assert!(changed(&registry, "x.go"));
    }

    #[tokio::test]
    async fn an_oversized_registration_is_trimmed_in_the_queue_and_reads_truncated() {
        let registry = registry();
        let (commands, mut sent) = mpsc::channel(8);
        let mut globs = vec![json!("a".repeat(MAX_QUEUED_COST))];
        globs.extend(vec![json!("**/*.go"); 4 * MAX_PARSED_WATCHERS]);
        let blocked = lock_std(&registry.shared.changing);

        registry
            .register_deferred(
                Some(&registration("a", &globs)),
                RequestId::Number(1),
                &commands,
            )
            .unwrap();
        // The worker may already have popped the job, so read what it would cost.
        let queued = trimmed(decode_registrations(Some(&registration("a", &globs))).unwrap());
        drop(blocked);

        assert!(queued.cost() <= MAX_PARSED_WATCHERS * ITEM_COST + MAX_TOTAL_GLOB_BYTES);
        assert!(sent.recv().await.is_some());
        assert_eq!(registry.coverage(), RegistrationCoverage::Truncated);
        assert!(changed(&registry, "x.go"));
    }

    #[tokio::test]
    async fn the_largest_trimmable_request_fits_an_empty_queue() {
        let prefix = "file:///ws/";
        let base = format!(
            "{prefix}{}",
            "b".repeat(MAX_QUEUED_BASE_BYTES - prefix.len())
        );
        let watchers = |pattern: String, count: usize| {
            vec![json!({"baseUri": base, "pattern": pattern}); count]
        };
        let one = registration("a", &watchers("*".to_owned(), MAX_PARSED_WATCHERS));
        let per_registration = MAX_TOTAL_GLOB_BYTES / MAX_GLOB_BYTES;
        let many: Vec<Value> = (0..MAX_PARSED_WATCHERS / per_registration)
            .map(|id| {
                let globs = watchers("a".repeat(MAX_GLOB_BYTES), per_registration);
                registration(&id.to_string(), &globs)["registrations"][0].clone()
            })
            .collect();

        for params in [one, json!({ "registrations": many })] {
            let cost = trimmed(decode_registrations(Some(&params)).unwrap()).cost();
            let registry = registry();
            let (commands, mut sent) = mpsc::channel(8);

            registry
                .register_deferred(Some(&params), RequestId::Number(1), &commands)
                .unwrap();

            assert!(cost <= MAX_QUEUED_COST, "{cost}");
            assert!(sent.recv().await.is_some());
            assert_eq!(registry.coverage(), RegistrationCoverage::Truncated);
        }
    }

    /// One request registering each `(id, count, glob)` in turn.
    fn entries(entries: &[(&str, usize, &str)]) -> Value {
        let registrations: Vec<Value> = entries
            .iter()
            .map(|&(id, count, glob)| {
                registration(id, &vec![json!(glob); count])["registrations"][0].clone()
            })
            .collect();
        json!({ "registrations": registrations })
    }

    #[tokio::test]
    async fn the_deferred_path_reads_truncated_like_the_synchronous_one() {
        let long = "a".repeat(MAX_GLOB_BYTES + 1);
        let cases = [
            registration("a", &[json!(long), json!("**/*.go")]),
            registration(&"i".repeat(MAX_REGISTRATION_ID_BYTES + 9), &[json!("**/*")]),
            registration("a", &vec![json!("**/*.go"); MAX_PARSED_WATCHERS + 1]),
            registration("a", &[json!("**/*.go")]),
            entries(&[
                ("a", MAX_PARSED_WATCHERS * 2, "**/*.x"),
                ("a", 3, "**/*.go"),
            ]),
            entries(&[
                (
                    &"i".repeat(MAX_REGISTRATION_ID_BYTES + 1),
                    MAX_PARSED_WATCHERS,
                    "**/*.x",
                ),
                ("b", 3, "**/*.go"),
            ]),
        ];
        for params in cases {
            let immediate = registry();
            immediate.register(Some(&params)).unwrap();
            let deferred = registry();
            let (commands, mut sent) = mpsc::channel(8);
            deferred
                .register_deferred(Some(&params), RequestId::Number(1), &commands)
                .unwrap();

            assert!(sent.recv().await.is_some());
            assert_eq!(deferred.coverage(), immediate.coverage());
            assert_eq!(changed(&deferred, "x.go"), changed(&immediate, "x.go"));
        }
    }

    #[test]
    fn the_drain_guard_ends_the_turn_only_on_unwind() {
        let queue = StdMutex::new(Queue {
            draining: true,
            ..Queue::default()
        });

        drop(DrainGuard(&queue));
        assert!(lock_std(&queue).draining);

        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _turn = DrainGuard(&queue);
            panic!("compile failed");
        }));
        assert!(unwound.is_err());
        assert!(!lock_std(&queue).draining);
    }

    #[tokio::test]
    async fn queue_accounting_returns_to_zero_after_many_id_heavy_jobs() {
        let registry = registry();
        let (commands, mut sent) = mpsc::channel(MAX_OWED_REPLIES + 1);
        let blocked = lock_std(&registry.shared.changing);
        for number in 0..MAX_OWED_REPLIES {
            let ids: Vec<String> = (0..16).map(|id| format!("{number}-{id}")).collect();
            let unregister = json!({"unregisterations": ids
                .iter()
                .map(|id| json!({"id": id, "method": DID_CHANGE_WATCHED_FILES}))
                .collect::<Vec<_>>()});
            registry
                .unregister_deferred(
                    Some(&unregister),
                    RequestId::Number(i64::try_from(number).unwrap()),
                    &commands,
                )
                .unwrap();
        }
        assert_eq!(
            lock_std(&registry.shared.queue).ids.len(),
            MAX_OWED_REPLIES * 16
        );
        drop(blocked);

        for _ in 0..MAX_OWED_REPLIES {
            assert!(sent.recv().await.is_some());
        }
        let queue = lock_std(&registry.shared.queue);
        assert!(queue.ids.is_empty());
        assert_eq!(queue.cost, 0);
        assert_eq!(queue.owed, 0);
    }
}
