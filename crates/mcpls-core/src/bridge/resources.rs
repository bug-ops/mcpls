//! MCP resource URI codec and subscription tracking for LSP diagnostics.
//!
//! Resources in mcpls use the `lsp-diagnostics:///` scheme (RFC 3986 compliant,
//! empty authority, percent-encoded path). Each resource corresponds to a single
//! file whose diagnostics are cached from LSP `textDocument/publishDiagnostics`
//! notifications.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use thiserror::Error;
use tokio::sync::RwLock;
use url::Url;

use super::state::{file_url, uri_to_path};
use super::workspace_roots::share_components;
use super::{ClientPath, DiagnosticsKey, InvalidClientPath, WorkspaceRoots};
use crate::error::{EchoedPath, EchoedUri};
use crate::lsp::BoundedUri;

/// URI scheme used for diagnostic resources.
const SCHEME: &str = "lsp-diagnostics";

/// Full scheme + authority prefix (`scheme://`).
///
/// Three-slash form (`lsp-diagnostics:///`) is produced by appending an empty
/// authority and the absolute path: `{PREFIX}{path}`.
pub(crate) const PREFIX: &str = "lsp-diagnostics://";

/// RFC 6570 template of a diagnostics resource URI, listed by
/// `resources/templates/list`: `path` is the list of the absolute path's
/// segments, so that `#`, `?` and `%` are percent-encoded.
pub(crate) const DIAGNOSTICS_URI_TEMPLATE: &str = "lsp-diagnostics://{/path*}";

/// How to expand [`DIAGNOSTICS_URI_TEMPLATE`].
pub(crate) const DIAGNOSTICS_URI_TEMPLATE_DESCRIPTION: &str = "LSP diagnostics of a file. Expand `path` as the list of the absolute path's segments (on Windows the first is the drive, such as `C:`), not as one string.";

/// Maximum number of resource URIs a single client session may subscribe to.
///
/// Guards against memory exhaustion from a misbehaving or adversarial client.
pub const MAX_SUBSCRIPTIONS: usize = 1_000;

/// Maximum number of concurrent `subscriptions/listen` streams, across all
/// transports.
///
/// Listen streams are bounded by their connection and take no
/// `max_concurrent_sessions` slot, so they need a cap of their own. A
/// constant, not a knob: it equals the default `HttpConfig` session cap and
/// is independent of the configured one.
pub(crate) const MAX_LISTEN_STREAMS: usize = 100;

/// Errors produced by the resource URI codec.
///
/// Every payload is escaped and bounded when the error is built, so `Debug` is
/// as bounded as `Display`, and an echoed URI is the one the client sent.
///
/// # Examples
///
/// ```
/// use mcpls_core::bridge::resources::{ResourceUriError, parse_uri};
///
/// let error = parse_uri("lsp-diagnostics://evil-host/x").unwrap_err();
/// assert!(matches!(error, ResourceUriError::NonEmptyAuthority(_)));
/// ```
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ResourceUriError {
    /// The path is relative or contains non-UTF-8 components.
    #[error("path must be absolute and valid UTF-8: {}", .0.as_str())]
    InvalidPath(EchoedPath),

    /// The path is on a network host, which a diagnostics URI cannot name:
    /// reading an authority is refused (#1020).
    #[error("a path on a network host has no diagnostics resource: {}", .0.as_str())]
    HostPath(EchoedPath),

    /// The URI does not start with the diagnostics scheme.
    #[error("expected '{SCHEME}:///' prefix in URI: {}", .0.as_str())]
    MissingScheme(EchoedUri),

    /// The URI names a host, which could reach a remote share.
    #[error("resource URI has a non-empty authority: {}", .0.as_str())]
    NonEmptyAuthority(EchoedUri),

    /// The URI is not parseable as a URL.
    #[error("malformed resource URI")]
    UrlParse(#[source] url::ParseError),

    /// The URI does not name a filesystem path.
    #[error("URI does not name a filesystem path: {}", .0.as_str())]
    NotAFilePath(EchoedUri),

    /// The decoded path is not an acceptable client path.
    #[error("decoded URI path is not acceptable")]
    ClientPath(#[source] InvalidClientPath),
}

/// Errors produced when adding a URI to a [`ResourceSubscriptions`] set.
#[derive(Debug, Error, PartialEq, Eq)]
pub(crate) enum SubscriptionError {
    /// The session's subscription set has already reached [`MAX_SUBSCRIPTIONS`].
    #[error("subscription limit of {MAX_SUBSCRIPTIONS} reached")]
    LimitReached,

    /// [`MAX_LISTEN_STREAMS`] listen streams are already open.
    #[error("listen stream limit of {MAX_LISTEN_STREAMS} reached")]
    ListenLimitReached,
}

impl From<SubscriptionError> for crate::error::Error {
    fn from(err: SubscriptionError) -> Self {
        match err {
            SubscriptionError::LimitReached => Self::SubscriptionLimitReached {
                max: MAX_SUBSCRIPTIONS,
            },
            SubscriptionError::ListenLimitReached => Self::ListenStreamsExhausted {
                max: MAX_LISTEN_STREAMS,
            },
        }
    }
}

/// Encode an absolute filesystem path into a `lsp-diagnostics:///…` resource URI.
///
/// Everything in a path segment but the RFC 3986 unreserved characters is
/// percent-encoded, including the `:` of a Windows drive, so the URI is exactly
/// what expanding the template of `resources/templates/list` yields and a client
/// can compare URIs as strings.
///
/// # Errors
///
/// Returns [`ResourceUriError::InvalidPath`] if the path is relative or
/// cannot be expressed as a valid file URI, and
/// [`ResourceUriError::HostPath`] for a path on a network host (UNC).
///
/// # Examples
///
/// ```
/// use std::path::Path;
/// use mcpls_core::bridge::resources::make_uri;
///
/// let uri = make_uri(Path::new("/home/user/main.rs")).unwrap();
/// assert!(uri.starts_with("lsp-diagnostics:///"));
/// # #[cfg(unix)]
/// assert_eq!(
///     make_uri(Path::new("/ws/@types/a+b.ts")).unwrap(),
///     "lsp-diagnostics:///ws/%40types/a%2Bb.ts"
/// );
/// ```
pub fn make_uri(path: &Path) -> Result<String, ResourceUriError> {
    let file_url =
        file_url(path).ok_or_else(|| ResourceUriError::InvalidPath(EchoedPath::new(path)))?;

    resource_uri_of(&file_url).ok_or_else(|| ResourceUriError::HostPath(EchoedPath::new(path)))
}

/// The resource URI of a `file://` URL. `url` has already encoded `%` and
/// everything non-ASCII; this encodes the reserved characters it leaves bare.
fn resource_uri_of(file_url: &Url) -> Option<String> {
    if file_url.host().is_some() {
        return None;
    }
    let mut uri = format!("{SCHEME}://");
    for byte in file_url.path().bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b'%' => {
                uri.push(char::from(byte));
            }
            _ => {
                uri.push('%');
                for nibble in [byte >> 4, byte & 0xF] {
                    uri.extend(
                        char::from_digit(u32::from(nibble), 16)
                            .map(|digit| digit.to_ascii_uppercase()),
                    );
                }
            }
        }
    }
    Some(uri)
}

/// The spelling [`make_uri`] gives the path `raw` names, or `raw` itself when it
/// names none, so that two spellings of one URI match without touching the
/// filesystem.
fn spelling_key(raw: &str) -> String {
    parse_uri(raw)
        .and_then(|path| make_uri(path.as_path()))
        .unwrap_or_else(|_| raw.to_owned())
}

/// The key a subscription of `raw` is held under, given the URI of its
/// canonical path.
///
/// A mapped network drive canonicalizes to a share, which no URI names. The
/// client's own spelling, which has no authority, keys it then, so subscribing
/// works as reading does; updates find it through its [`ShareFile`].
fn subscription_key(canonical: Result<String, ResourceUriError>, raw: &str) -> Option<String> {
    match canonical {
        Ok(uri) => Some(uri),
        Err(ResourceUriError::HostPath(_)) => parse_uri(raw).is_ok().then(|| spelling_key(raw)),
        Err(_) => None,
    }
}

/// Decode a `lsp-diagnostics:///…` resource URI back to an absolute filesystem path.
///
/// # Errors
///
/// Returns an error if the URI does not start with the expected scheme,
/// or if the percent-encoded path cannot be mapped to a filesystem path
/// (including a decoded NUL byte).
///
/// # Examples
///
/// ```
/// use std::path::Path;
/// use mcpls_core::bridge::resources::{make_uri, parse_uri};
///
/// let path = Path::new("/home/user/main.rs");
/// let uri = make_uri(path).unwrap();
/// let recovered = parse_uri(&uri).unwrap();
/// assert_eq!(recovered.as_path(), path);
/// ```
pub fn parse_uri(uri: &str) -> Result<ClientPath, ResourceUriError> {
    if !uri.starts_with(PREFIX) {
        return Err(ResourceUriError::MissingScheme(EchoedUri::new(uri)));
    }

    // Require empty authority: the character immediately after `://` must be `/`.
    // This blocks `lsp-diagnostics://evil-host/path` → UNC path on Windows.
    let after_prefix = &uri[PREFIX.len()..];
    if !after_prefix.starts_with('/') {
        return Err(ResourceUriError::NonEmptyAuthority(EchoedUri::new(uri)));
    }

    let file_uri = format!("file://{after_prefix}");
    let url = Url::parse(&file_uri).map_err(ResourceUriError::UrlParse)?;

    let path = url
        .to_file_path()
        .map_err(|()| ResourceUriError::NotAFilePath(EchoedUri::new(uri)))?;
    ClientPath::try_from(path).map_err(ResourceUriError::ClientPath)
}

/// A file on a network share, as the `file://host/...` URIs of the pump and the
/// disk sweep name it: lowercase host and decoded path, case-folded on Windows.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ShareFile {
    host: String,
    path: String,
}

impl ShareFile {
    /// The share file `file` names; `None` for a URI without a host.
    pub(crate) fn of_uri(file: &lsp_types::Uri) -> Option<Self> {
        let (host, components) = share_components(&Url::parse(file.as_ref()).ok()?)?;
        let mut path = components.join("/");
        if cfg!(windows) {
            path.make_ascii_lowercase();
        }
        Some(Self { host, path })
    }
}

/// What a subscription held under an authority-free spelling needs to be found
/// again for the share file it stands for.
#[derive(Debug, Clone)]
struct ShareTarget {
    file: ShareFile,
    cache_key: DiagnosticsKey,
}

impl ShareTarget {
    fn of_uri(file: &lsp_types::Uri) -> Option<Self> {
        Some(Self {
            file: ShareFile::of_uri(file)?,
            cache_key: DiagnosticsKey::of(file),
        })
    }
}

/// A `lsp-diagnostics:///` resource URI in the form the diagnostics pump
/// publishes under -- the only key subscription and delivery state uses.
///
/// The fields are private, so a value is either the result of
/// [`Self::resolve`] (a client URI parsed, workspace-checked and re-encoded
/// from its canonical path) or of [`Self::for_canonical_file`] (derived from a
/// file an LSP server or the tracker named). Raw client strings
/// therefore cannot reach the subscription set, the pending set or the
/// delivery target without going through one of them.
///
/// Equality and hashing use the URI alone.
#[derive(Debug, Clone)]
pub(crate) struct DiagnosticsResourceUri {
    uri: String,
    /// Set when the file is on a network share, which `uri` cannot name.
    share: Option<ShareTarget>,
}

impl PartialEq for DiagnosticsResourceUri {
    fn eq(&self, other: &Self) -> bool {
        self.uri == other.uri
    }
}

impl Eq for DiagnosticsResourceUri {}

impl Hash for DiagnosticsResourceUri {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.uri.hash(state);
    }
}

/// A URI an LSP server published diagnostics for, paired with the canonical
/// URI of the same file.
///
/// A server may publish through a symlinked spelling of a path (rust-analyzer
/// does, for cargo-metadata paths); keying by that raw spelling would never
/// match a subscription or read made through the canonical path. The only
/// constructor is [`Self::from_canonical_path`], fed by the pump's resolver,
/// so a published URI cannot reach the cache index or a subscription key
/// without being canonicalized and workspace-checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PublishedDiagnosticsUri {
    source: BoundedUri,
    canonical: BoundedUri,
    /// Whether the server spelled the path canonically, decided on the paths
    /// rather than the URI text so percent-encoding and drive-letter case
    /// cannot make a canonical spelling look like an alias.
    is_canonical: bool,
    /// How the canonical path was obtained.
    form: CanonicalForm,
}

/// How trustworthy the canonical path handed to
/// [`PublishedDiagnosticsUri::from_canonical_path`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CanonicalForm {
    /// Produced by canonicalizing the filesystem (now or earlier).
    Resolved,
    /// The filesystem could not be asked; the published spelling stood in.
    /// Never reported as canonical, so a stand-in cannot pass for the real
    /// key in the alias index.
    Fallback,
}

impl PublishedDiagnosticsUri {
    /// Pairs `published` with its already-resolved `canonical_path`, checking
    /// the result against `roots`.
    ///
    /// Returns `None` for a canonical path that cannot be encoded as a URI
    /// within [`BoundedUri::MAX_BYTES`] or that lies outside every root (for
    /// example a symlink pointing out of the workspace). Resolving the path is
    /// [`PublishedPathResolver`](super::PublishedPathResolver)'s job.
    pub(super) fn from_canonical_path(
        published: &BoundedUri,
        published_path: &Path,
        canonical_path: &Path,
        form: CanonicalForm,
        roots: &WorkspaceRoots,
    ) -> Option<Self> {
        let canonical = BoundedUri::try_from(super::try_path_to_uri(canonical_path)?).ok()?;
        // A share canonicalizes to a verbatim path, so equal URI text counts too.
        let is_canonical = form == CanonicalForm::Resolved
            && (same_path(published_path, canonical_path) || *published == canonical);
        roots.contains_canonical(canonical_path).then(|| Self {
            source: published.clone(),
            canonical,
            is_canonical,
            form,
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test(source: lsp_types::Uri, canonical: lsp_types::Uri) -> Self {
        Self::for_test_with_form(source, canonical, CanonicalForm::Resolved)
    }

    #[cfg(test)]
    pub(crate) fn for_test_with_form(
        source: lsp_types::Uri,
        canonical: lsp_types::Uri,
        form: CanonicalForm,
    ) -> Self {
        let is_canonical = source == canonical && form == CanonicalForm::Resolved;
        let bounded = |uri| BoundedUri::try_from(uri).expect("test URI is within the bound");
        Self {
            source: bounded(source),
            canonical: bounded(canonical),
            is_canonical,
            form,
        }
    }

    /// Whether the canonical path came from the filesystem or stood in for it.
    pub(crate) const fn form(&self) -> CanonicalForm {
        self.form
    }

    /// Whether the server published under the canonical spelling of the path.
    pub(crate) const fn is_canonical(&self) -> bool {
        self.is_canonical
    }

    /// The URI exactly as the server published it.
    pub(crate) const fn source(&self) -> &lsp_types::Uri {
        self.source.uri()
    }

    /// The canonical URI of the published file.
    pub(crate) const fn canonical(&self) -> &lsp_types::Uri {
        self.canonical.uri()
    }
}

/// Path equality as the platform's filesystem sees the spelling: drive
/// letters and names are case-insensitive on Windows only.
fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
    } else {
        a == b
    }
}

/// A client resource URI resolved against the workspace roots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedResource {
    /// Canonical filesystem path the URI refers to.
    pub(crate) path: PathBuf,
    /// URI re-encoded from [`Self::path`].
    pub(crate) uri: DiagnosticsResourceUri,
}

impl DiagnosticsResourceUri {
    /// Parses `raw`, validates the path against `roots` (canonicalizing it)
    /// and re-encodes the canonical path.
    ///
    /// Touches the filesystem; call from a blocking context when resolving
    /// many URIs.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::ResourceUri`] when `raw` is not a well-formed
    /// `lsp-diagnostics:///` URI, the workspace validation error when the
    /// path is missing or outside `roots`, or [`crate::Error::PathToUri`] when
    /// the canonical path cannot be encoded again.
    pub(crate) fn resolve(
        raw: &str,
        roots: &WorkspaceRoots,
    ) -> crate::error::Result<ResolvedResource> {
        let parsed = parse_uri(raw)?;
        // `canonicalize` yields a `\\?\` verbatim path on Windows, which LSP
        // servers never publish; `dunce` strips it where that is safe.
        let validated = roots.validate_blocking(&parsed)?;
        let path = dunce::simplified(validated.as_path()).to_path_buf();
        let uri = subscription_key(make_uri(&path), raw)
            .map(|uri| Self {
                uri,
                share: super::try_path_to_uri(&path).and_then(|file| ShareTarget::of_uri(&file)),
            })
            .ok_or_else(|| crate::Error::PathToUri(path.clone()))?;
        Ok(ResolvedResource { path, uri })
    }

    /// The key the pump derives for a file an LSP server published
    /// diagnostics for: the canonical form, so it matches the key
    /// [`Self::resolve`] derives from a client URI for the same file.
    #[cfg(test)]
    pub(crate) fn for_published(published: &PublishedDiagnosticsUri) -> Option<Self> {
        Self::for_canonical_file(published.canonical())
    }

    /// The key for a file the tracker holds, given its canonical LSP URI;
    /// `None` for a file on a network share, whose keys are the subscriptions'.
    pub(crate) fn for_canonical_file(file: &lsp_types::Uri) -> Option<Self> {
        let uri = make_uri(&uri_to_path(file)?).ok()?;
        Some(Self { uri, share: None })
    }

    /// The share file this subscription stands for, if it is on a share.
    pub(crate) fn share_file(&self) -> Option<&ShareFile> {
        self.share.as_ref().map(|share| &share.file)
    }

    /// The diagnostics cache key of that share file, which the URI alone does
    /// not give.
    pub(crate) fn share_cache_key(&self) -> Option<&DiagnosticsKey> {
        self.share.as_ref().map(|share| &share.cache_key)
    }

    /// The wire form of the URI.
    pub(crate) fn as_str(&self) -> &str {
        &self.uri
    }

    #[cfg(test)]
    pub(crate) fn for_test(uri: &str) -> Self {
        Self {
            uri: uri.to_owned(),
            share: None,
        }
    }

    /// What [`Self::resolve`] builds for `raw` when it canonicalizes to the
    /// share `file`, which only Windows can produce from a real path.
    #[cfg(test)]
    pub(crate) fn share_for_test(raw: &str, file: &lsp_types::Uri) -> Self {
        Self {
            uri: spelling_key(raw),
            share: ShareTarget::of_uri(file),
        }
    }
}

impl fmt::Display for DiagnosticsResourceUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.uri)
    }
}

impl From<DiagnosticsResourceUri> for String {
    fn from(uri: DiagnosticsResourceUri) -> Self {
        uri.uri
    }
}

/// Internal state guarded by [`ResourceSubscriptions`]'s `RwLock`.
#[derive(Debug, Default)]
struct SubscriptionState {
    /// Canonical resource URIs currently subscribed -- what the diagnostics
    /// pump checks against.
    canonical: HashSet<DiagnosticsResourceUri>,
    /// Client-supplied ("raw") URI -> canonical URI, recorded at subscribe
    /// time for entries where the two differ (symlink, macOS `/var` vs
    /// `/private/var`, ...). Lets a later `unsubscribe` for the same raw URI
    /// still resolve to the right entry even if canonicalizing it at
    /// unsubscribe time fails, e.g. because the file was deleted since
    /// subscribing (#499).
    aliases: HashMap<String, DiagnosticsResourceUri>,
}

/// Tracks which MCP resource URIs the client has subscribed to.
///
/// The hot read path (pump tasks checking before sending notifications) uses
/// a `RwLock` so concurrent readers do not block each other.
#[derive(Debug)]
pub(crate) struct ResourceSubscriptions(RwLock<SubscriptionState>);

impl Default for ResourceSubscriptions {
    fn default() -> Self {
        Self::new()
    }
}

impl ResourceSubscriptions {
    /// Create an empty subscription set.
    #[must_use]
    pub fn new() -> Self {
        Self(RwLock::new(SubscriptionState::default()))
    }

    /// Create a set pre-populated with `uris`, for request-scoped sessions
    /// whose subscriptions are fixed up front (`subscriptions/listen`).
    pub(crate) fn from_canonical(uris: impl IntoIterator<Item = DiagnosticsResourceUri>) -> Self {
        Self(RwLock::new(SubscriptionState {
            canonical: uris.into_iter().collect(),
            aliases: HashMap::new(),
        }))
    }

    /// Add a URI to the subscription set.
    ///
    /// Returns `Ok(true)` if newly inserted, `Ok(false)` if already present.
    ///
    /// # Errors
    ///
    /// Returns [`SubscriptionError::LimitReached`] if the set has already
    /// reached [`MAX_SUBSCRIPTIONS`] and `uri` is not already a member.
    pub(crate) async fn subscribe(
        &self,
        uri: DiagnosticsResourceUri,
    ) -> Result<bool, SubscriptionError> {
        let mut state = self.0.write().await;
        if !state.canonical.contains(&uri) && state.canonical.len() >= MAX_SUBSCRIPTIONS {
            return Err(SubscriptionError::LimitReached);
        }
        // Replaced, not just inserted: a remapped drive keeps the spelling and moves the share.
        Ok(state.canonical.replace(uri).is_none())
    }

    /// Record that `raw_uri` (the client-supplied URI, before
    /// canonicalization) currently corresponds to `canonical_uri`, so a
    /// later [`Self::unsubscribe`] for the same raw URI still resolves even
    /// if canonicalization fails by then (#499). A no-op when the two spell
    /// the same path, or when `canonical_uri` is not (or is no longer) an actual
    /// subscribed entry -- the latter also closes a race against a
    /// concurrent [`Self::unsubscribe`] landing between a caller's own
    /// `subscribe`/`record_alias` pair.
    ///
    /// Drops any existing alias that already points at `canonical_uri`
    /// before inserting the new one, so at most one alias is kept per
    /// canonical entry. This keeps the alias map's size structurally bounded
    /// by the canonical set's size (itself capped at [`MAX_SUBSCRIPTIONS`] by
    /// [`Self::subscribe`]), instead of an independent bound: without this,
    /// re-subscribing under many distinct raw encodings of the same
    /// already-subscribed file (each a no-op against the canonical set, so
    /// never gated by the subscribe cap) could otherwise exhaust an
    /// independent alias-count bound on a single file, starving aliases for
    /// every other subscription.
    ///
    /// Residual (#499): one-alias-per-canonical narrows but does not fully
    /// eliminate the leak this exists to close. A file subscribed under two
    /// distinct raw URIs, then deleted, then unsubscribed via the
    /// non-latest raw form still leaks one slot -- self-healing the moment
    /// the client instead unsubscribes via the latest recorded form.
    pub(crate) async fn record_alias(
        &self,
        raw_uri: String,
        canonical_uri: &DiagnosticsResourceUri,
    ) {
        let raw_uri = spelling_key(&raw_uri);
        if raw_uri == canonical_uri.as_str() {
            return;
        }
        let mut state = self.0.write().await;
        if !state.canonical.contains(canonical_uri) {
            return;
        }
        state.aliases.retain(|_, c| c != canonical_uri);
        state.aliases.insert(raw_uri, canonical_uri.clone());
    }

    /// Check whether the subscription set is empty.
    ///
    /// Used as a fast path in the diagnostics pump to skip URI construction
    /// when no client has subscribed yet.
    pub async fn is_empty(&self) -> bool {
        self.0.read().await.canonical.is_empty()
    }

    /// Remove a subscription from the set.
    ///
    /// A recorded alias for `raw` (see `Self::record_alias`, crate-private)
    /// wins, so a symlink retargeted since subscribing still removes the entry
    /// it was subscribed under. Otherwise `canonical` (when the caller could
    /// canonicalize the client URI) is tried, then `raw` itself. Percent-encoding
    /// differences between spellings of `raw` do not matter.
    ///
    /// Returns the canonical URI that was removed, or `None` if no
    /// subscription matched -- the caller needs it to purge the same entry
    /// from any state keyed by canonical URI when `raw` was an alias.
    pub(crate) async fn unsubscribe(
        &self,
        canonical: Option<&DiagnosticsResourceUri>,
        raw: &str,
    ) -> Option<DiagnosticsResourceUri> {
        let raw = spelling_key(raw);
        let mut state = self.0.write().await;
        let removed = state
            .aliases
            .remove(&raw)
            .and_then(|aliased| state.canonical.take(&aliased))
            .or_else(|| canonical.and_then(|c| state.canonical.take(c)))
            // Lookup key only: `take` returns the stored entry, never this value.
            .or_else(|| {
                state.canonical.take(&DiagnosticsResourceUri {
                    uri: raw,
                    share: None,
                })
            });
        if let Some(removed) = &removed {
            state.aliases.retain(|_, c| c != removed);
        }
        drop(state);
        removed
    }

    /// The subscriptions that stand for the share file `file`.
    pub(crate) async fn keys_for_share(&self, file: &ShareFile) -> Vec<DiagnosticsResourceUri> {
        self.0
            .read()
            .await
            .canonical
            .iter()
            .filter(|uri| uri.share_file() == Some(file))
            .cloned()
            .collect()
    }

    /// A copy of the canonical subscription set, so a caller can evaluate a
    /// predicate on each URI without holding the subscription lock.
    pub(crate) async fn snapshot(&self) -> Vec<DiagnosticsResourceUri> {
        self.0.read().await.canonical.iter().cloned().collect()
    }

    /// Check if a URI is currently subscribed.
    pub(crate) async fn contains(&self, uri: &DiagnosticsResourceUri) -> bool {
        self.0.read().await.canonical.contains(uri)
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use std::fmt::Write as _;

    use super::*;

    /// RFC 6570 expansion of [`DIAGNOSTICS_URI_TEMPLATE`] for a list value:
    /// each item is `/`-prefixed with everything but unreserved characters
    /// percent-encoded.
    fn expand_template<'a>(items: impl IntoIterator<Item = &'a str>) -> String {
        let mut uri = DIAGNOSTICS_URI_TEMPLATE
            .strip_suffix("{/path*}")
            .unwrap()
            .to_owned();
        for item in items {
            uri.push('/');
            for byte in item.bytes() {
                match byte {
                    b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                        uri.push(char::from(byte));
                    }
                    _ => write!(uri, "%{byte:02X}").unwrap(),
                }
            }
        }
        uri
    }

    #[cfg(unix)]
    #[test]
    fn a_template_expansion_parses_back_to_the_same_path() {
        let segments = ["ws", "dir:1", "a b#?%.rs", "\u{fc}\u{4e2d}.rs"];
        let path = PathBuf::from(format!("/{}", segments.join("/")));

        let parsed = parse_uri(&expand_template(segments)).unwrap();

        assert_eq!(parsed.as_path(), path);
    }

    #[cfg(unix)]
    #[test]
    fn make_uri_spells_a_path_as_the_template_expansion_does() {
        let segments = ["ws", "@types", "a+b:(c)[d]=e,f;g!$&'*", "% #?", "\u{fc}.rs"];
        let path = PathBuf::from(format!("/{}", segments.join("/")));

        assert_eq!(make_uri(&path).unwrap(), expand_template(segments));
    }

    #[test]
    fn a_drive_letter_is_spelled_as_the_template_expansion_does() {
        let file_url = Url::parse("file:///C:/ws/a%20b+c.rs").unwrap();

        assert_eq!(
            resource_uri_of(&file_url).unwrap(),
            expand_template(["C:", "ws", "a b+c.rs"])
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unsubscribe_matches_any_spelling_of_a_vanished_file() {
        let canonical = DiagnosticsResourceUri::for_test("lsp-diagnostics:///gone/%40a.rs");
        let subscriptions = ResourceSubscriptions::new();
        subscriptions.subscribe(canonical.clone()).await.unwrap();
        subscriptions
            .record_alias("lsp-diagnostics:///link/@a.rs".to_owned(), &canonical)
            .await;

        let by_alias = subscriptions
            .unsubscribe(None, "lsp-diagnostics:///link/%40a.rs")
            .await;
        subscriptions.subscribe(canonical.clone()).await.unwrap();
        let by_canonical = subscriptions
            .unsubscribe(None, "lsp-diagnostics:///gone/@a.rs")
            .await;

        assert_eq!(by_alias.as_ref(), Some(&canonical));
        assert_eq!(by_canonical, Some(canonical));
        assert!(subscriptions.is_empty().await);
    }

    #[cfg(unix)]
    #[test]
    fn a_string_given_to_the_list_template_never_names_another_path() {
        let path = "/ws/a b#?.rs";

        let parsed = parse_uri(&expand_template([path]));

        assert!(
            parsed
                .as_ref()
                .map_or(true, |parsed| parsed.as_path() == Path::new(path)),
            "{parsed:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_template_expansion_parses_back_to_the_same_path() {
        let parsed = parse_uri(&expand_template(["C:", "ws", "a b#?.rs"])).unwrap();

        assert_eq!(parsed.as_path(), Path::new(r"C:\ws\a b#?.rs"));
    }

    #[cfg(windows)]
    #[test]
    fn a_string_given_to_the_list_template_is_rejected() {
        assert!(parse_uri(&expand_template([r"C:\ws\a.rs"])).is_err());
    }
    #[cfg(unix)]
    use crate::test_lsp::client_path;

    fn roots_of(root: &Path) -> WorkspaceRoots {
        WorkspaceRoots::from_paths(&[root.to_path_buf()]).unwrap()
    }

    // ------------------------------------------------------------------
    // URI codec
    // ------------------------------------------------------------------

    #[cfg(windows)]
    #[test]
    fn test_make_uri_encodes_a_windows_rooted_path_without_a_drive() {
        let uri = make_uri(Path::new(r"\ws\main.rs")).unwrap();
        assert_eq!(uri, "lsp-diagnostics:///ws/main.rs");
    }

    #[test]
    fn test_make_uri_rejects_relative_path() {
        let result = make_uri(Path::new("relative/path.rs"));
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_uri_rejects_wrong_scheme() {
        let result = parse_uri("file:///home/user/main.rs");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_uri_rejects_decoded_nul() {
        let drive = if cfg!(windows) { "C:/" } else { "" };
        let result = parse_uri(&format!("lsp-diagnostics:///{drive}ws/a%00b.rs"));
        assert_matches!(result, Err(ResourceUriError::ClientPath(_)));
    }

    /// A file on a mapped network drive canonicalizes to a share, which has no
    /// resource URI; subscribing keys it by the client's own spelling.
    #[test]
    fn test_a_network_share_is_keyed_by_the_spelling_the_client_sent() {
        let sent = "lsp-diagnostics:///Z:/ws/a.rs";
        let share = || ResourceUriError::HostPath(EchoedPath::new(Path::new("share")));

        let key = subscription_key(Err(share()), sent);

        assert_eq!(key, Some(spelling_key(sent)));
        assert!(
            key.unwrap().starts_with("lsp-diagnostics:///"),
            "no authority"
        );
        assert_eq!(
            subscription_key(Err(share()), "lsp-diagnostics://share/ws/a.rs"),
            None
        );
        assert_eq!(
            subscription_key(Ok("lsp-diagnostics:///ws/a.rs".to_owned()), sent).as_deref(),
            Some("lsp-diagnostics:///ws/a.rs")
        );
    }

    /// #1020: a URL with a host has no resource URI, on every platform.
    #[test]
    fn test_a_file_url_with_a_host_has_no_resource_uri() {
        let url = Url::parse("file://server/share/a.rs").unwrap();

        assert_eq!(resource_uri_of(&url), None);
    }

    /// #1020: a UNC path is refused when the URI is made, so it is never listed.
    #[cfg(windows)]
    #[test]
    fn test_make_uri_refuses_a_unc_path() {
        assert_matches!(
            make_uri(Path::new(r"\\server\share\a.rs")),
            Err(ResourceUriError::HostPath(_))
        );
    }

    /// #958: each refusal has its own reason and echoes what the client sent.
    #[test]
    fn test_parse_uri_reasons_echo_the_client_uri() {
        assert_matches!(
            parse_uri("file:///a.rs"),
            Err(ResourceUriError::MissingScheme(echo)) if echo.as_str() == "file:///a.rs"
        );
        assert_matches!(
            parse_uri("lsp-diagnostics://host/a.rs"),
            Err(ResourceUriError::NonEmptyAuthority(echo))
                if echo.as_str() == "lsp-diagnostics://host/a.rs"
        );
    }

    #[test]
    fn test_parse_uri_rejects_http_scheme() {
        let result = parse_uri("https://example.com/file.rs");
        assert!(result.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn test_make_uri_simple_path() {
        let uri = make_uri(Path::new("/home/user/main.rs")).unwrap();
        assert_eq!(uri, "lsp-diagnostics:///home/user/main.rs");
    }

    #[cfg(unix)]
    #[test]
    fn test_make_uri_scheme_prefix() {
        let uri = make_uri(Path::new("/tmp/file.rs")).unwrap();
        assert!(uri.starts_with("lsp-diagnostics:///"));
    }

    #[cfg(unix)]
    #[test]
    fn test_parse_uri_simple() {
        let path = PathBuf::from("/home/user/main.rs");
        let uri = make_uri(&path).unwrap();
        let recovered = parse_uri(&uri).unwrap();
        assert_eq!(recovered.as_path(), path);
    }

    /// Round-trip: paths with spaces, unicode, `%`, `?`, `#`.
    #[cfg(unix)]
    #[test]
    fn test_round_trip_special_chars() {
        let paths = [
            "/home/user/my file.rs",
            "/tmp/café/main.rs",
            "/data/100%/test.rs",
            "/workspace/query?param/file.rs",
            "/repo/branch#fragment/src.rs",
            "/путь/к/файлу.rs",
        ];

        for raw in &paths {
            let path = PathBuf::from(raw);
            let uri = make_uri(&path).expect(raw);
            assert!(
                uri.starts_with("lsp-diagnostics:///"),
                "URI should start with correct scheme: {uri}"
            );
            let recovered = parse_uri(&uri).expect(&uri);
            assert_eq!(recovered.as_path(), path, "Round-trip failed for: {raw}");
        }
    }

    /// Snapshot test: verify the on-wire form uses three slashes and percent-encoding.
    #[cfg(unix)]
    #[test]
    fn test_wire_format_percent_encoded() {
        let path = Path::new("/home/user/my file.rs");
        let uri = make_uri(path).unwrap();
        // Space must be percent-encoded as %20
        assert!(uri.contains("%20"), "Expected %20 in: {uri}");
        assert!(uri.starts_with("lsp-diagnostics:///"));
    }

    /// #265 regression: all seven RFC 3986 §2.2 "other reserved" characters
    /// must be percent-encoded in `lsp-diagnostics://` URIs, same as
    /// `file://` URIs from `try_path_to_uri` (see
    /// `test_path_to_uri_percent_encodes_all_rfc3986_other_reserved_chars`
    /// in `state.rs`). `{`, `}`, and backtick are already encoded by the
    /// `url` crate on serialization; `[`, `]`, `^`, `|` are handled
    /// explicitly by `encode_rfc3986_path_chars`.
    #[cfg(unix)]
    #[test]
    fn test_make_uri_percent_encodes_reserved_chars() {
        let path = Path::new("/home/user/test[]^|{}`.ts");
        let uri = make_uri(path).unwrap();

        for (raw, encoded) in [
            ('[', "%5B"),
            (']', "%5D"),
            ('^', "%5E"),
            ('|', "%7C"),
            ('{', "%7B"),
            ('}', "%7D"),
            ('`', "%60"),
        ] {
            assert!(
                uri.contains(encoded),
                "expected {raw:?} to be percent-encoded as {encoded} in {uri}"
            );
        }
        assert!(
            !uri.contains(['[', ']', '^', '|', '{', '}', '`']),
            "no raw reserved characters should remain in {uri}"
        );
        assert_eq!(parse_uri(&uri).unwrap().as_path(), path);
    }

    // ------------------------------------------------------------------
    // DiagnosticsResourceUri
    // ------------------------------------------------------------------

    use crate::bridge::resolve_one;
    use crate::test_lsp::{diagnostics_uri as u, workspace_with_main_rs as workspace};

    #[test]
    fn test_resolve_rejects_foreign_scheme() {
        let (_dir, root, _file) = workspace();
        let err = DiagnosticsResourceUri::resolve(
            "file:///tmp/main.rs",
            &WorkspaceRoots::from_paths(&[root]).unwrap(),
        )
        .unwrap_err();
        assert_matches!(err, crate::Error::ResourceUri(_), "got {err:?}");
    }

    #[test]
    fn test_resolve_rejects_non_empty_authority() {
        let (_dir, root, _file) = workspace();
        let err = DiagnosticsResourceUri::resolve(
            "lsp-diagnostics://host/main.rs",
            &WorkspaceRoots::from_paths(&[root]).unwrap(),
        )
        .unwrap_err();
        assert_matches!(err, crate::Error::ResourceUri(_), "got {err:?}");
    }

    /// #571: a subscribe URI naming a file through the configured symlinked
    /// spelling of the root resolves to the canonical file.
    #[cfg(unix)]
    #[test]
    fn test_resolve_admits_configured_symlink_spelling() {
        let (_dir, root, file) = workspace();
        let link = root.join("link_to_root");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let roots = roots_of(&link);

        let raw = make_uri(&link.join(file.strip_prefix(&root).unwrap())).unwrap();
        let resolved = DiagnosticsResourceUri::resolve(&raw, &roots).unwrap();

        assert_eq!(resolved.path, file);
    }

    /// #575: a subscribe URI whose path decodes to a NUL byte is an invalid
    /// URI, which classifies as caller-fault.
    #[test]
    fn test_resolve_nul_uri_is_invalid_params() {
        let (_dir, root, _file) = workspace();

        let err =
            DiagnosticsResourceUri::resolve("lsp-diagnostics:///ws/a%00b.rs", &roots_of(&root))
                .unwrap_err();

        assert_eq!(
            err.mcp_error_kind(),
            crate::error::McpErrorKind::InvalidParams
        );
    }

    #[test]
    fn test_resolve_rejects_path_outside_workspace() {
        let (_dir, root, _file) = workspace();
        let (_other_dir, _other_root, other_file) = workspace();
        let raw = make_uri(&other_file).unwrap();
        assert!(
            DiagnosticsResourceUri::resolve(&raw, &WorkspaceRoots::from_paths(&[root]).unwrap())
                .is_err()
        );
    }

    #[test]
    fn test_resolve_rejects_missing_file() {
        let (_dir, root, _file) = workspace();
        let raw = make_uri(&root.join("missing.rs")).unwrap();
        assert!(
            DiagnosticsResourceUri::resolve(&raw, &WorkspaceRoots::from_paths(&[root]).unwrap())
                .is_err()
        );
    }

    #[test]
    fn test_resolve_yields_canonical_path_and_uri() {
        let (_dir, root, file) = workspace();
        let raw = make_uri(&file).unwrap();
        let resolved =
            DiagnosticsResourceUri::resolve(&raw, &WorkspaceRoots::from_paths(&[root]).unwrap())
                .unwrap();
        assert_eq!(resolved.path, file);
        assert_eq!(resolved.uri.as_str(), raw);
    }

    #[cfg(unix)]
    #[test]
    fn test_resolve_canonicalizes_symlinked_path() {
        let (_dir, root, file) = workspace();
        let link = root.join("link.rs");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let raw = make_uri(&link).unwrap();
        let resolved =
            DiagnosticsResourceUri::resolve(&raw, &WorkspaceRoots::from_paths(&[root]).unwrap())
                .unwrap();
        assert_eq!(resolved.uri.as_str(), make_uri(&file).unwrap());
    }

    #[tokio::test]
    async fn test_for_published_matches_resolve_for_same_file() {
        let (_dir, root, file) = workspace();
        let roots = WorkspaceRoots::from_paths(&[root]).unwrap();
        let resolved = DiagnosticsResourceUri::resolve(&make_uri(&file).unwrap(), &roots).unwrap();
        let published = crate::bridge::path_to_uri(&file).unwrap();
        let published = resolve_one(&published, &roots).await.unwrap();
        assert_eq!(
            DiagnosticsResourceUri::for_published(&published),
            Some(resolved.uri)
        );
    }

    #[test]
    fn test_from_canonical_path_refuses_a_canonical_uri_past_the_bound() {
        let (_dir, root, file) = workspace();
        let roots = WorkspaceRoots::from_paths(std::slice::from_ref(&root)).unwrap();
        let published = BoundedUri::try_from(crate::bridge::path_to_uri(&file).unwrap()).unwrap();
        let long = (0..=BoundedUri::MAX_BYTES / 100).fold(root, |dir, _| dir.join("d".repeat(99)));

        let result = PublishedDiagnosticsUri::from_canonical_path(
            &published,
            &file,
            &long,
            CanonicalForm::Fallback,
            &roots,
        );

        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn test_published_resolve_rejects_non_file_uri() {
        let (_dir, root, _file) = workspace();
        let uri = lsp_types::Uri::from("untitled:Untitled-1");
        assert_eq!(resolve_one(&uri, &roots_of(&root)).await, None);
    }

    /// Percent-encoding the path must not make a canonical spelling look like
    /// an alias.
    #[tokio::test]
    async fn test_published_resolve_percent_encoded_spelling_is_canonical() {
        let (_dir, root, file) = workspace();
        let canonical = crate::bridge::path_to_uri(&file).unwrap();
        let encoded = lsp_types::Uri::from(canonical.as_ref().replace("main.rs", "main%2Ers"));
        assert_ne!(encoded, canonical);

        let published = resolve_one(&encoded, &roots_of(&root)).await.unwrap();

        assert!(published.is_canonical());
        assert_eq!(published.canonical(), &canonical);
    }

    #[tokio::test]
    async fn test_published_resolve_deleted_file_keeps_canonical_form() {
        let (_dir, root, file) = workspace();
        std::fs::remove_file(&file).unwrap();
        let uri = crate::bridge::path_to_uri(&file).unwrap();

        let published = resolve_one(&uri, &roots_of(&root)).await.unwrap();

        assert_eq!(published.canonical(), &uri);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_published_resolve_maps_symlink_to_canonical_key() {
        let (_dir, root, file) = workspace();
        let link = root.join("link.rs");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let link_uri = crate::bridge::path_to_uri(&link).unwrap();

        let published = resolve_one(&link_uri, &roots_of(&root)).await.unwrap();

        assert_eq!(published.source(), &link_uri);
        assert_eq!(
            published.canonical(),
            &crate::bridge::path_to_uri(&file).unwrap()
        );
        let client_side = crate::bridge::Translator::cached_diagnostics_uri(
            &roots_of(&root),
            &client_path(&link),
        )
        .await
        .unwrap();
        assert_eq!(published.canonical(), &client_side);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_published_resolve_drops_symlink_pointing_outside() {
        let (_dir, root, _file) = workspace();
        let outside = tempfile::TempDir::new().unwrap();
        std::fs::write(outside.path().join("x.rs"), "").unwrap();
        let link = root.join("out.rs");
        std::os::unix::fs::symlink(outside.path().join("x.rs"), &link).unwrap();
        let link_uri = crate::bridge::path_to_uri(&link).unwrap();

        assert_eq!(resolve_one(&link_uri, &roots_of(&root)).await, None);
    }

    // ------------------------------------------------------------------
    // ResourceSubscriptions
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn test_subscribe_and_contains() {
        let subs = ResourceSubscriptions::new();
        let uri = u("lsp-diagnostics:///home/user/main.rs");

        assert!(!subs.contains(&uri).await);
        assert!(subs.subscribe(uri.clone()).await.unwrap());
        assert!(subs.contains(&uri).await);
    }

    #[tokio::test]
    async fn test_from_canonical_prepopulates() {
        let uri = u("lsp-diagnostics:///tmp/file.rs");
        let subs = ResourceSubscriptions::from_canonical([uri.clone()]);
        assert!(subs.contains(&uri).await);
        assert!(!subs.is_empty().await);
    }

    #[tokio::test]
    async fn test_subscribe_duplicate_returns_false() {
        let subs = ResourceSubscriptions::new();
        let uri = u("lsp-diagnostics:///tmp/file.rs");
        assert!(subs.subscribe(uri.clone()).await.unwrap());
        assert!(!subs.subscribe(uri).await.unwrap());
    }

    #[tokio::test]
    async fn test_unsubscribe() {
        let subs = ResourceSubscriptions::new();
        let uri = u("lsp-diagnostics:///tmp/file.rs");
        subs.subscribe(uri.clone()).await.unwrap();
        assert_eq!(
            subs.unsubscribe(Some(&uri), uri.as_str()).await,
            Some(uri.clone())
        );
        assert!(!subs.contains(&uri).await);
    }

    #[tokio::test]
    async fn test_unsubscribe_nonexistent_returns_none() {
        let subs = ResourceSubscriptions::new();
        let missing = u("lsp-diagnostics:///nonexistent.rs");
        assert!(
            subs.unsubscribe(Some(&missing), missing.as_str())
                .await
                .is_none()
        );
    }

    /// Without a canonical URI (canonicalization failed) the raw string still
    /// removes an entry whose canonical form equals it.
    #[tokio::test]
    async fn test_unsubscribe_without_canonical_matches_raw_verbatim() {
        let subs = ResourceSubscriptions::new();
        let uri = u("lsp-diagnostics:///tmp/file.rs");
        subs.subscribe(uri.clone()).await.unwrap();
        assert_eq!(subs.unsubscribe(None, uri.as_str()).await, Some(uri));
    }

    /// #499: a stale raw URI recorded via `record_alias` must still resolve
    /// to the canonical entry `subscribe` created, even though the raw and
    /// canonical strings differ (e.g. a symlink or macOS `/var` vs
    /// `/private/var`).
    #[tokio::test]
    async fn test_unsubscribe_resolves_recorded_alias() {
        let subs = ResourceSubscriptions::new();
        let raw = "lsp-diagnostics:///var/tmp/file.rs";
        let canonical = u("lsp-diagnostics:///private/var/tmp/file.rs");

        subs.subscribe(canonical.clone()).await.unwrap();
        subs.record_alias(raw.to_owned(), &canonical).await;
        assert!(subs.contains(&canonical).await);

        assert_eq!(subs.unsubscribe(None, raw).await, Some(canonical.clone()));
        assert!(!subs.contains(&canonical).await);
    }

    /// A re-canonicalization that now yields a different URI (symlink
    /// retargeted since subscribing) falls back to the recorded alias.
    #[tokio::test]
    async fn test_unsubscribe_alias_wins_over_retargeted_canonical() {
        let subs = ResourceSubscriptions::new();
        let raw = "lsp-diagnostics:///link.rs";
        let (a, b) = (u("lsp-diagnostics:///a.rs"), u("lsp-diagnostics:///b.rs"));
        subs.subscribe(a.clone()).await.unwrap();
        subs.subscribe(b.clone()).await.unwrap();
        subs.record_alias(raw.to_owned(), &a).await;

        assert_eq!(subs.unsubscribe(Some(&b), raw).await, Some(a.clone()));
        assert!(!subs.contains(&a).await);
        assert!(subs.contains(&b).await, "the retargeted entry must survive");
    }

    #[tokio::test]
    async fn test_unsubscribe_falls_back_to_alias_when_canonical_changed() {
        let subs = ResourceSubscriptions::new();
        let raw = "lsp-diagnostics:///link.rs";
        let original = u("lsp-diagnostics:///old.rs");
        let retargeted = u("lsp-diagnostics:///new.rs");

        subs.subscribe(original.clone()).await.unwrap();
        subs.record_alias(raw.to_owned(), &original).await;

        assert_eq!(
            subs.unsubscribe(Some(&retargeted), raw).await,
            Some(original.clone())
        );
        assert!(!subs.contains(&original).await);
    }

    /// `record_alias` is a no-op when the raw and canonical URIs are equal
    /// (the common case), so it never grows the alias map for entries that
    /// don't need it.
    #[tokio::test]
    async fn test_record_alias_noop_when_raw_equals_canonical() {
        let subs = ResourceSubscriptions::new();
        let uri = u("lsp-diagnostics:///tmp/file.rs");
        subs.subscribe(uri.clone()).await.unwrap();
        subs.record_alias(uri.as_str().to_owned(), &uri).await;

        assert_eq!(subs.unsubscribe(Some(&uri), uri.as_str()).await, Some(uri));
    }

    /// Unsubscribing under the canonical URI directly must also clear any
    /// aliases that pointed at it, so the alias map does not accumulate
    /// stale entries for already-removed subscriptions.
    #[tokio::test]
    async fn test_unsubscribe_by_canonical_clears_stale_aliases() {
        let subs = ResourceSubscriptions::new();
        let raw = "lsp-diagnostics:///var/tmp/file.rs";
        let canonical = u("lsp-diagnostics:///private/var/tmp/file.rs");

        subs.subscribe(canonical.clone()).await.unwrap();
        subs.record_alias(raw.to_owned(), &canonical).await;

        assert!(subs.unsubscribe(Some(&canonical), "other").await.is_some());
        assert!(subs.unsubscribe(None, raw).await.is_none());
    }

    /// #499 site fix (impl-critic C1): only the most recently recorded alias
    /// for a given canonical URI is kept, so the alias map's size stays
    /// structurally tied to the (already `MAX_SUBSCRIPTIONS`-capped)
    /// canonical set's size.
    #[tokio::test]
    async fn test_record_alias_keeps_only_latest_alias_per_canonical() {
        let subs = ResourceSubscriptions::new();
        let canonical = u("lsp-diagnostics:///file.rs");
        subs.subscribe(canonical.clone()).await.unwrap();

        let raws = [
            "lsp-diagnostics:///link-a/file.rs",
            "lsp-diagnostics:///link-b/file.rs",
            "lsp-diagnostics:///link-c/file.rs",
        ];
        for raw in raws {
            subs.record_alias(raw.to_owned(), &canonical).await;
        }

        for raw in &raws[..raws.len() - 1] {
            assert!(subs.unsubscribe(None, raw).await.is_none());
        }
        let latest = raws.last().unwrap();
        assert!(subs.unsubscribe(None, latest).await.is_some());
        assert!(!subs.contains(&canonical).await);
    }

    /// #499 site fix (impl-critic C3): `record_alias` is a no-op when its
    /// canonical URI is not (or is no longer) an actual subscribed entry.
    /// Subscribing `canonical` *after* the no-op call isolates the guard: had
    /// it recorded the alias anyway, `raw` would now resolve to the entry.
    #[tokio::test]
    async fn test_record_alias_noop_for_unsubscribed_canonical() {
        let subs = ResourceSubscriptions::new();
        let raw = "lsp-diagnostics:///var/tmp/file.rs";
        let canonical = u("lsp-diagnostics:///private/var/tmp/file.rs");

        subs.record_alias(raw.to_owned(), &canonical).await;

        subs.subscribe(canonical.clone()).await.unwrap();
        assert!(subs.unsubscribe(None, raw).await.is_none());
        assert!(subs.unsubscribe(Some(&canonical), raw).await.is_some());
    }

    #[tokio::test]
    async fn test_subscribe_cap_exceeded() {
        let subs = ResourceSubscriptions::new();
        for i in 0..MAX_SUBSCRIPTIONS {
            subs.subscribe(u(&format!("lsp-diagnostics:///file{i}.rs")))
                .await
                .unwrap();
        }
        let result = subs.subscribe(u("lsp-diagnostics:///overflow.rs")).await;
        assert_eq!(result, Err(SubscriptionError::LimitReached));
    }
}
