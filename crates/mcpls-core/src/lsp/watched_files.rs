//! The file watchers one connection's server registered through
//! `client/registerCapability` for `workspace/didChangeWatchedFiles`.
//!
//! The reader loop writes the registry before it answers, and the watcher
//! under `runtime/file_watch` reads it to pick the changes each server wants.
//! A registry lives and dies with its connection.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::SystemTime;

use globset::{GlobBuilder, GlobMatcher};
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

/// The change kinds a watcher asked for; never empty.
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
}

/// A compiled glob and what its paths are relative to.
#[derive(Debug)]
enum WatchPattern {
    Absolute(GlobMatcher),
    Relative { base: PathBuf, matcher: GlobMatcher },
}

impl WatchPattern {
    fn matches(&self, path: &Path) -> bool {
        match self {
            Self::Absolute(matcher) => matcher.is_match(slashed(path)),
            Self::Relative { base, matcher } => {
                strip_base(path, base).is_some_and(|rest| matcher.is_match(slashed(rest)))
            }
        }
    }
}

/// `path` with `/` separators, which is how globs are written.
fn slashed(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.into_owned()
    }
}

/// The part of `path` below `base`, with the platform's case rule.
fn strip_base<'p>(path: &'p Path, base: &Path) -> Option<&'p Path> {
    let mut components = path.components();
    base.components()
        .all(|expected| {
            components
                .next()
                .is_some_and(|actual| component_eq(actual, expected))
        })
        .then_some(components.as_path())
}

fn component_eq(a: Component<'_>, b: Component<'_>) -> bool {
    if CASE_INSENSITIVE {
        a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
    } else {
        a == b
    }
}

#[derive(Debug)]
struct FileWatcher {
    pattern: WatchPattern,
    kinds: WatchKinds,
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
    registrations: BTreeMap<RegistrationId, Vec<FileWatcher>>,
    coverage: RegistrationCoverage,
    closed: bool,
    /// Since when changes were missed because no watcher was left.
    lapsed: Option<SystemTime>,
}

impl RegistryState {
    fn watcher_count(&self) -> usize {
        self.registrations.values().map(Vec::len).sum()
    }

    /// Notes the lapse that begins when a change leaves no watcher behind.
    fn note_lapse(&mut self, had_watchers: bool) {
        if had_watchers && self.registrations.is_empty() {
            self.lapsed.get_or_insert_with(SystemTime::now);
        }
    }
}

/// The watchers one connection's server registered.
#[derive(Debug)]
pub struct WatchRegistry {
    roots: WorkspaceRoots,
    started: SystemTime,
    signal: WatchSignal,
    state: StdMutex<RegistryState>,
}

impl WatchRegistry {
    /// An empty registry for a connection starting now, whose relative bases
    /// must lie under `roots`.
    pub fn new(roots: WorkspaceRoots, signal: WatchSignal) -> Self {
        Self {
            roots,
            started: SystemTime::now(),
            signal,
            state: StdMutex::default(),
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
        let truncated = {
            let mut state = lock_std(&self.state);
            if state.closed {
                return Ok(());
            }
            let before = state.coverage;
            let had_watchers = !state.registrations.is_empty();
            for (id, watchers) in decoded {
                self.record(&mut state, id, watchers);
            }
            state.note_lapse(had_watchers);
            before == RegistrationCoverage::Complete
                && state.coverage == RegistrationCoverage::Truncated
        };
        if truncated {
            warn!("file watcher registrations exceed the limit; some are ignored");
        }
        self.signal.raise();
        Ok(())
    }

    fn record(&self, state: &mut RegistryState, id: String, watchers: Vec<FileSystemWatcher>) {
        let Some(id) = RegistrationId::new(id) else {
            state.coverage = RegistrationCoverage::Truncated;
            return;
        };
        state.registrations.remove(&id);
        if state.registrations.len() >= MAX_REGISTRATIONS {
            state.coverage = RegistrationCoverage::Truncated;
            return;
        }
        let room = MAX_WATCHERS.saturating_sub(state.watcher_count());
        if watchers.len() > room {
            state.coverage = RegistrationCoverage::Truncated;
        }
        let mut compiled = Vec::new();
        for watcher in watchers.into_iter().take(room) {
            match self.compile(watcher) {
                Ok(Some(watcher)) => compiled.push(watcher),
                Ok(None) => {}
                Err(OverLong) => state.coverage = RegistrationCoverage::Truncated,
            }
        }
        if !compiled.is_empty() {
            state.registrations.insert(id, compiled);
        }
    }

    /// `Ok(None)` for a watcher that can never match.
    fn compile(&self, watcher: FileSystemWatcher) -> Result<Option<FileWatcher>, OverLong> {
        let Some(kinds) = WatchKinds::from_lsp(watcher.kind) else {
            return Ok(None);
        };
        let pattern = match watcher.glob_pattern {
            GlobPattern::Pattern(glob) => compile_glob(&glob)?.map(WatchPattern::Absolute),
            GlobPattern::RelativePattern(relative) => {
                let uri = match relative.base_uri {
                    BaseUri::WorkspaceFolder(folder) => folder.uri,
                    BaseUri::Uri(uri) => uri,
                };
                let base = uri_to_path(&uri)
                    .map(|path| lexically_normalize(&path))
                    .filter(|path| self.roots.admits_lexically(path));
                match (base, compile_glob(&relative.pattern)?) {
                    (Some(base), Some(matcher)) => Some(WatchPattern::Relative { base, matcher }),
                    _ => None,
                }
            }
        };
        Ok(pattern.map(|pattern| FileWatcher { pattern, kinds }))
    }

    /// Drops the registrations a `client/unregisterCapability` request names;
    /// an unknown id changes nothing.
    ///
    /// # Errors
    ///
    /// `-32602` when the params do not decode.
    pub fn unregister(&self, params: Option<&Value>) -> Result<(), JsonRpcError> {
        let UnregistrationParams { unregisterations } = decode(params)?;
        let mut removed = false;
        {
            let mut state = lock_std(&self.state);
            let had_watchers = !state.registrations.is_empty();
            for entry in unregisterations {
                if let Some(id) = RegistrationId::new(entry.id) {
                    removed |= state.registrations.remove(&id).is_some();
                }
            }
            state.note_lapse(had_watchers);
        }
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

    /// Whether some watcher wants a `kind` change of `path`.
    pub fn matches(&self, path: &Path, kind: FileChangeKind) -> bool {
        lock_std(&self.state)
            .registrations
            .values()
            .flatten()
            .any(|watcher| watcher.kinds.contains(kind) && watcher.pattern.matches(path))
    }
}

/// A glob past [`MAX_GLOB_BYTES`].
struct OverLong;

/// `Ok(None)` for a glob that does not compile.
fn compile_glob(glob: &str) -> Result<Option<GlobMatcher>, OverLong> {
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
        .ok()
        .map(|glob| glob.compile_matcher()))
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
        registry.matches(&root().join(name), FileChangeKind::Changed)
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
        assert!(registry.matches(&root().join("a.fk"), FileChangeKind::Deleted));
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
}
