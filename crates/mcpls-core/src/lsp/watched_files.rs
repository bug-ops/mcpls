//! The file watchers one connection's server registered through
//! `client/registerCapability` for `workspace/didChangeWatchedFiles`.
//!
//! The reader loop writes the registry before it answers, and the watcher
//! under `runtime/file_watch` takes a [`WatchSnapshot`] of it to pick the
//! changes each server wants. Globs are compiled once per registration, with
//! no lock a reader takes held. A registry lives and dies with its connection.

use std::borrow::{Borrow, Cow};
use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::SystemTime;

use globset::{Candidate, Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use lsp_types::{
    BaseUri, DidChangeWatchedFilesRegistrationOptions, ErrorCodes, FileChangeType,
    FileSystemWatcher, GlobPattern, Registration, RegistrationParams, UnregistrationParams,
    WatchKind,
};
use serde::Deserialize as _;
use serde_json::Value;
use tokio::sync::Notify;
use tracing::warn;

use super::lifecycle::SpawnTrust;
use super::types::JsonRpcError;
use crate::bridge::{WorkspaceRoots, lexically_normalize, uri_to_path};
use crate::config::{ClientFileWatching, CommandStem};
use crate::util::lock_std;

/// Most registrations kept for one connection.
const MAX_REGISTRATIONS: usize = 64;

/// Most watchers kept for one connection, over all registrations.
const MAX_WATCHERS: usize = 512;

/// Most watchers parsed for one request. Replacing a registration within the
/// request spends it again, so repeating an id cannot buy unbounded work.
const MAX_PARSED_WATCHERS: usize = 2 * MAX_WATCHERS;

/// Longest accepted glob, in bytes.
const MAX_GLOB_BYTES: usize = 1024;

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
        let enabled = key.map_or_else(
            || !stem.is(SELF_WATCHING_STEM),
            |key| key == ClientFileWatching::Enabled,
        );
        if enabled {
            Self::Enabled
        } else {
            Self::Disabled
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

/// A set of change kinds; a watcher's own is never empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WatchKinds(u8);

impl WatchKinds {
    const ALL: u8 = 0b111;

    const fn bit(kind: FileChangeKind) -> u8 {
        match kind {
            FileChangeKind::Created => 0b001,
            FileChangeKind::Changed => 0b010,
            FileChangeKind::Deleted => 0b100,
        }
    }

    /// The kinds of a watcher; absent means all, and `None` means none.
    fn from_lsp(kind: Option<WatchKind>) -> Option<Self> {
        let Some(kind) = kind else {
            return Some(Self(Self::ALL));
        };
        let bits = u8::try_from(u32::from(kind) & u32::from(Self::ALL)).unwrap_or(Self::ALL);
        (bits != 0).then_some(Self(bits))
    }

    const fn contains(self, kind: FileChangeKind) -> bool {
        self.0 & Self::bit(kind) != 0
    }

    /// The kinds in both; may be empty.
    const fn and(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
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

impl Borrow<[OsString]> for BaseKey {
    fn borrow(&self) -> &[OsString] {
        &self.0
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
#[derive(Debug)]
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
                .fold(WatchKinds(WatchKinds::ALL), |all, &kinds| all.and(kinds));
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

/// One registration compiled, shared by every snapshot until it is replaced.
#[derive(Debug)]
struct RegistrationUnit {
    /// Watchers counted against [`MAX_WATCHERS`].
    watchers: usize,
    plain: Option<Arc<PatternSet>>,
    relative: Vec<(BaseKey, Arc<PatternSet>)>,
}

impl RegistrationUnit {
    /// `None` when no glob compiles.
    fn compile(watchers: Vec<ParsedWatcher>, joint: BuildSet) -> Option<Self> {
        let count = watchers.len();
        let mut plain = Vec::new();
        let mut based: HashMap<BaseKey, Vec<(Glob, WatchKinds)>> = HashMap::new();
        for watcher in watchers {
            let member = (watcher.glob, watcher.kinds);
            match watcher.base {
                Some(base) => based.entry(base).or_default().push(member),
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
            watchers: count,
            plain,
            relative,
        })
    }
}

/// The watchers of one registry at one moment, matched without any lock.
#[derive(Debug, Default)]
pub struct WatchSnapshot {
    plain: Vec<Arc<PatternSet>>,
    relative: HashMap<BaseKey, Vec<Arc<PatternSet>>>,
}

impl WatchSnapshot {
    fn assemble<'a>(units: impl Iterator<Item = &'a Arc<RegistrationUnit>>) -> Self {
        let mut snapshot = Self::default();
        for unit in units {
            snapshot.plain.extend(unit.plain.clone());
            for (base, set) in &unit.relative {
                snapshot
                    .relative
                    .entry(base.clone())
                    .or_default()
                    .push(Arc::clone(set));
            }
        }
        snapshot
    }

    /// Whether some watcher wants a `kind` change of `path`.
    pub fn matches(&self, path: &Path, kind: FileChangeKind) -> bool {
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
        if self.relative.is_empty() {
            return false;
        }
        let BaseKey(key) = BaseKey::of(path);
        let mut rest = path.components();
        (1..=key.len()).any(|depth| {
            rest.next();
            let Some(sets) = key
                .get(..depth)
                .and_then(|ancestor| self.relative.get(ancestor))
            else {
                return false;
            };
            let text = slashed(rest.as_path());
            let candidate = Candidate::new(text.as_ref());
            sets.iter()
                .any(|set| set.matches(&candidate, kind, &mut hits))
        })
    }
}

/// A registration id within [`MAX_REGISTRATION_ID_BYTES`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct RegistrationId(String);

impl RegistrationId {
    fn new(id: String) -> Option<Self> {
        (id.len() <= MAX_REGISTRATION_ID_BYTES).then_some(Self(id))
    }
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
}

impl RegistryState {
    fn watcher_counts(&self) -> BTreeMap<RegistrationId, usize> {
        self.registrations
            .iter()
            .map(|(id, unit)| (id.clone(), unit.watchers))
            .collect()
    }

    fn publish(&mut self) {
        self.snapshot = Arc::new(WatchSnapshot::assemble(self.registrations.values()));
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
    /// replaced and only its last watchers are compiled. `counts` holds the
    /// watchers of each recorded id. Only watchers there is room for are
    /// parsed, at most [`MAX_PARSED_WATCHERS`] of them.
    fn new(
        mut counts: BTreeMap<RegistrationId, usize>,
        registrations: Vec<(String, Vec<FileSystemWatcher>)>,
        parse: impl Fn(FileSystemWatcher) -> Result<Option<ParsedWatcher>, OverLong>,
    ) -> Self {
        let mut changes = BTreeMap::new();
        let mut coverage = RegistrationCoverage::Complete;
        let mut budget = MAX_PARSED_WATCHERS;
        for (id, watchers) in registrations {
            let Some(id) = RegistrationId::new(id) else {
                coverage = RegistrationCoverage::Truncated;
                continue;
            };
            counts.remove(&id);
            changes.insert(id.clone(), None);
            if counts.len() >= MAX_REGISTRATIONS {
                coverage = RegistrationCoverage::Truncated;
                continue;
            }
            let room = MAX_WATCHERS.saturating_sub(counts.values().sum());
            let admitted = room.min(budget);
            if watchers.len() > admitted {
                coverage = RegistrationCoverage::Truncated;
            }
            budget = budget.saturating_sub(watchers.len().min(admitted));
            let mut kept = Vec::new();
            for watcher in watchers.into_iter().take(admitted) {
                match parse(watcher) {
                    Ok(Some(watcher)) => kept.push(watcher),
                    Ok(None) => {}
                    Err(OverLong) => coverage = RegistrationCoverage::Truncated,
                }
            }
            if !kept.is_empty() {
                counts.insert(id.clone(), kept.len());
                changes.insert(id, Some(kept));
            }
        }
        Self { changes, coverage }
    }
}

/// The watchers one connection's server registered.
#[derive(Debug)]
pub struct WatchRegistry {
    roots: WorkspaceRoots,
    started: SystemTime,
    signal: WatchSignal,
    /// Held while the registrations change, so globs compile outside `state`.
    /// Never held across an `await`.
    changing: StdMutex<()>,
    state: StdMutex<RegistryState>,
    joint: BuildSet,
}

impl WatchRegistry {
    /// An empty registry for a connection starting now, whose relative bases
    /// must lie under `roots`.
    pub fn new(roots: WorkspaceRoots, signal: WatchSignal) -> Self {
        Self {
            roots,
            started: SystemTime::now(),
            signal,
            changing: StdMutex::default(),
            state: StdMutex::default(),
            joint: build_set,
        }
    }

    /// Records the watched-file registrations of a `client/registerCapability`
    /// request; other methods are ignored. Past a bound the rest is dropped
    /// and the coverage reads [`RegistrationCoverage::Truncated`]; a glob that
    /// does not compile is skipped.
    ///
    /// # Errors
    ///
    /// `-32602` when the params or the options of a watched-file registration
    /// do not decode; nothing is recorded then.
    pub fn register(&self, params: Option<&Value>) -> Result<(), JsonRpcError> {
        let RegistrationParams { registrations } = decode(params)?;
        let decoded = registrations
            .into_iter()
            .filter(|registration| registration.method == DID_CHANGE_WATCHED_FILES)
            .map(decode_options)
            .collect::<Result<Vec<_>, _>>()?;
        if decoded.is_empty() {
            return Ok(());
        }
        match self.apply(decoded) {
            Applied::Closed => return Ok(()),
            Applied::NewlyTruncated => {
                warn!("file watcher registrations exceed the limit; some are ignored");
            }
            Applied::Recorded => {}
        }
        self.signal.raise();
        Ok(())
    }

    fn apply(&self, registrations: Vec<(String, Vec<FileSystemWatcher>)>) -> Applied {
        let _changing = lock_std(&self.changing);
        let counts = {
            let state = lock_std(&self.state);
            if state.closed {
                return Applied::Closed;
            }
            state.watcher_counts()
        };
        let plan =
            RegistrationPlan::new(counts, registrations, |watcher| self.parse_watcher(watcher));
        let units: Vec<_> = plan
            .changes
            .into_iter()
            .map(|(id, watchers)| {
                let unit =
                    watchers.and_then(|watchers| RegistrationUnit::compile(watchers, self.joint));
                (id, unit.map(Arc::new))
            })
            .collect();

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
        if plan.coverage == RegistrationCoverage::Truncated {
            state.coverage = RegistrationCoverage::Truncated;
        }
        state.note_lapse(had_watchers);
        state.publish();
        if before == state.coverage {
            Applied::Recorded
        } else {
            Applied::NewlyTruncated
        }
    }

    /// `Ok(None)` for a watcher that can never match.
    fn parse_watcher(&self, watcher: FileSystemWatcher) -> Result<Option<ParsedWatcher>, OverLong> {
        let Some(kinds) = WatchKinds::from_lsp(watcher.kind) else {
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

    /// Drops the registrations a `client/unregisterCapability` request names;
    /// an unknown id changes nothing.
    ///
    /// # Errors
    ///
    /// `-32602` when the params do not decode.
    pub fn unregister(&self, params: Option<&Value>) -> Result<(), JsonRpcError> {
        let UnregistrationParams { unregisterations } = decode(params)?;
        let removed = {
            let _changing = lock_std(&self.changing);
            let mut state = lock_std(&self.state);
            let had_watchers = !state.registrations.is_empty();
            let mut removed = false;
            for entry in unregisterations {
                if let Some(id) = RegistrationId::new(entry.id) {
                    removed |= state.registrations.remove(&id).is_some();
                }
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
        Ok(())
    }

    /// Forgets everything and ignores later registrations; the connection ended.
    pub fn close(&self) {
        {
            let mut state = lock_std(&self.state);
            state.closed = true;
            state.registrations.clear();
            state.publish();
        }
        self.signal.raise();
    }

    /// Whether no watcher is recorded.
    pub fn is_empty(&self) -> bool {
        lock_std(&self.state).registrations.is_empty()
    }

    /// Whether everything asked for is recorded.
    #[cfg(test)]
    pub fn coverage(&self) -> RegistrationCoverage {
        lock_std(&self.state).coverage
    }

    /// Since when the server had no watcher left, once per lapse; asked when
    /// it watches again.
    pub fn take_lapse(&self) -> Option<SystemTime> {
        lock_std(&self.state).lapsed.take()
    }

    /// When the connection started.
    pub const fn started(&self) -> SystemTime {
        self.started
    }

    /// The watchers recorded now, to match changes against.
    pub fn snapshot(&self) -> Arc<WatchSnapshot> {
        Arc::clone(&lock_std(&self.state).snapshot)
    }
}

/// What became of a registration request.
enum Applied {
    Recorded,
    /// Recorded, and a bound cut something off for the first time.
    NewlyTruncated,
    /// The connection ended first.
    Closed,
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

fn decode_options(
    registration: Registration,
) -> Result<(String, Vec<FileSystemWatcher>), JsonRpcError> {
    let options = registration
        .register_options
        .as_ref()
        .and_then(|options| DidChangeWatchedFilesRegistrationOptions::deserialize(options).ok())
        .ok_or_else(invalid_params)?;
    Ok((registration.id, options.watchers))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Barrier;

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
            self.kinds & WatchKinds::bit(kind) != 0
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
            lock_std(&registry.state)
                .watcher_counts()
                .values()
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
}
