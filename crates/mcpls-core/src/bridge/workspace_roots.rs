//! Workspace root set shared by every path-validation site.
//!
//! A [`WorkspaceRoots`] holds the canonical roots plus the lexical aliases a
//! client may legitimately name them by (configured form, logical `$PWD`).
//! Aliases are precomputed once so [`WorkspaceRoots::validate`] can reject an
//! out-of-workspace path without touching the filesystem.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf, Prefix, PrefixComponent};
use std::sync::Arc;

use lsp_types::Uri;
use thiserror::Error as ThisError;
use tracing::{debug, info, warn};
use url::Url;

use super::{ClientPath, uri_to_path};
use crate::config::ConfiguredRoot;
use crate::error::{BackgroundTask, ConfigError, Error, ErrorChain};
use crate::util::on_blocking_pool;

mod open_contained;

/// How path components are compared during containment checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaseRule {
    Exact,
    FoldAscii,
}

impl CaseRule {
    /// Rule for lexical pre-checks: platforms with case-insensitive default
    /// filesystems may only be more permissive than the canonical check.
    const LEXICAL: Self = if cfg!(any(windows, target_os = "macos")) {
        Self::FoldAscii
    } else {
        Self::Exact
    };

    fn components_eq(self, a: Component<'_>, b: Component<'_>) -> bool {
        match (a, b) {
            (Component::Prefix(a), Component::Prefix(b)) => prefix_eq(a, b),
            _ => match self {
                Self::Exact => a == b,
                Self::FoldAscii => a
                    .as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy()),
            },
        }
    }
}

/// Drive letters compare equal across `C:` and `\\?\C:`, and network shares
/// across `\\server\share` and `\\?\UNC\server\share` (dunce keeps the
/// verbatim form for paths beyond `MAX_PATH`).
fn prefix_eq(a: PrefixComponent<'_>, b: PrefixComponent<'_>) -> bool {
    let same_name = |x: &std::ffi::OsStr, y: &std::ffi::OsStr| {
        x.to_string_lossy()
            .eq_ignore_ascii_case(&y.to_string_lossy())
    };
    match (a.kind(), b.kind()) {
        (Prefix::Disk(x) | Prefix::VerbatimDisk(x), Prefix::Disk(y) | Prefix::VerbatimDisk(y)) => {
            x.eq_ignore_ascii_case(&y)
        }
        (
            Prefix::UNC(server_a, share_a) | Prefix::VerbatimUNC(server_a, share_a),
            Prefix::UNC(server_b, share_b) | Prefix::VerbatimUNC(server_b, share_b),
        ) => same_name(server_a, server_b) && same_name(share_a, share_b),
        _ => a == b,
    }
}

/// The part of `path` below `root`, matching components with `rule`.
///
/// The single notion of "under a root": lookup and remainder come from the
/// same component walk, so they cannot disagree (`C:` vs `\\?\C:`).
fn strip_root<'p>(path: &'p Path, root: &Path, rule: CaseRule) -> Option<&'p Path> {
    let mut components = path.components();
    root.components()
        .all(|r| components.next().is_some_and(|c| rule.components_eq(c, r)))
        .then_some(components.as_path())
}

fn is_within(path: &Path, root: &Path, rule: CaseRule) -> bool {
    strip_root(path, root, rule).is_some()
}

/// Whether two paths name one file by spelling alone, with the platform's
/// lenient case rule. No filesystem access, so links are not followed.
pub fn same_file_lexical(a: &Path, b: &Path) -> bool {
    strip_root(a, b, CaseRule::LEXICAL).is_some_and(|rest| rest.as_os_str().is_empty())
}

/// Resolves `.` and `..` without touching the filesystem; `..` never rises
/// above the root.
pub fn lexically_normalize(path: &Path) -> PathBuf {
    let mut parts: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match parts.last() {
                Some(Component::Normal(_)) => {
                    parts.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => parts.push(component),
            },
            other => parts.push(other),
        }
    }
    parts.iter().collect()
}

/// Canonicalizes one existing path; injectable so tests can simulate a slow
/// or failing filesystem.
pub type CanonicalizeFn = dyn Fn(&Path) -> io::Result<PathBuf> + Send + Sync;

/// Outcome of [`WorkspaceRoots::edit_uri_verdict`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditUriVerdict {
    /// The URI may be written through.
    Admitted,
    /// The URI is not provably inside a workspace root, or could not be
    /// resolved.
    OutOfWorkspace,
    /// The path carries a name the filesystem rejects (too long, NUL byte),
    /// so it can name no file regardless of the roots.
    InvalidPath,
}

/// Why a path has no canonical form right now.
#[derive(Debug, ThisError)]
pub enum Unresolved {
    /// The filesystem failed in a way that may not repeat; never cached.
    #[error("transient filesystem error")]
    Transient(#[source] io::Error),
    /// The path carries a name that can never exist (`InvalidFilename`, for
    /// example `ENAMETOOLONG`, or a NUL byte); permanent, so never retried or
    /// cached.
    #[error("path contains a name the filesystem rejects")]
    InvalidName(#[source] io::Error),
    /// A symlink loop or a directory the process may not search; a retry
    /// cannot fix it, so it is never retried or cached. A later publish of the
    /// same path tries again.
    #[error("path cannot be walked")]
    Unwalkable(#[source] io::Error),
    /// Not even the root of the path could be canonicalized.
    #[error("no ancestor of the path exists")]
    NoExistingAncestor,
    /// A `..` component: resolving it lexically after a missing component
    /// could step around a symlink, so the path is refused outright.
    #[error("path contains a `..` component")]
    ParentComponent,
}

/// Whether `error` is `ELOOP`; `io::ErrorKind::FilesystemLoop` is unstable, so
/// the raw errno is compared.
#[cfg(unix)]
fn is_symlink_loop(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::ELOOP)
}

/// Windows reports its own code for a symlink loop, which stays transient.
#[cfg(not(unix))]
const fn is_symlink_loop(_error: &io::Error) -> bool {
    false
}

/// Canonicalizes `path` on disk. A dangling symlink is `NotFound` for
/// `canonicalize` but exists as a link, so falling back to its parent would
/// admit a path whose write lands outside the workspace; it is refused.
fn canonicalize_on_disk(path: &Path) -> io::Result<PathBuf> {
    dunce::canonicalize(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound && std::fs::symlink_metadata(path).is_ok() {
            io::Error::other("dangling symlink")
        } else {
            error
        }
    })
}

/// Canonicalizes the longest existing ancestor of `path` with `canonicalize`
/// and appends the remainder, so a not-yet-created (or since-deleted) file
/// still gets a canonical form.
///
/// The single canonicalization policy of the bridge. Falls back to the next
/// ancestor only on [`io::ErrorKind::NotFound`] and
/// [`io::ErrorKind::NotADirectory`]. A path with a `..` component is
/// [`Unresolved::ParentComponent`] and an [`io::ErrorKind::InvalidFilename`]
/// from any ancestor is [`Unresolved::InvalidName`]: both are permanent
/// refusals, as is a NUL byte (refused before any syscall) or an
/// [`io::ErrorKind::InvalidInput`] from the filesystem. A symlink loop
/// (`ELOOP`) and a directory the process may not
/// search ([`io::ErrorKind::PermissionDenied`]) are [`Unresolved::Unwalkable`],
/// permanent for the publish. A legitimate server publishes canonical paths, so
/// the lexical join of a missing tail would bypass symlinks that `..` should
/// have followed; a name the kernel rejects can neither exist nor be walked
/// past safely, since a symlink may sit deeper than the failing component.
/// Every other error is [`Unresolved::Transient`].
pub fn canonicalize_existing_prefix(
    path: &Path,
    canonicalize: &CanonicalizeFn,
) -> Result<PathBuf, Unresolved> {
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(Unresolved::ParentComponent);
    }
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(Unresolved::InvalidName(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains a NUL byte",
        )));
    }
    for ancestor in path.ancestors() {
        match canonicalize(ancestor) {
            Ok(canonical) => {
                return path
                    .strip_prefix(ancestor)
                    .map(|rest| lexically_normalize(&canonical.join(rest)))
                    .map_err(|_| Unresolved::NoExistingAncestor);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::InvalidFilename | io::ErrorKind::InvalidInput
                ) =>
            {
                return Err(Unresolved::InvalidName(e));
            }
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied || is_symlink_loop(&e) => {
                return Err(Unresolved::Unwalkable(e));
            }
            Err(e) => return Err(Unresolved::Transient(e)),
        }
    }
    Err(Unresolved::NoExistingAncestor)
}

/// Classifies an I/O failure on a client path: a path that cannot name a file
/// is malformed, anything else is an I/O error.
fn path_io_error(path: &Path, source: io::Error) -> Error {
    match source.kind() {
        io::ErrorKind::NotADirectory
        | io::ErrorKind::InvalidFilename
        | io::ErrorKind::InvalidInput => Error::MalformedPath {
            path: path.to_path_buf(),
            source,
        },
        _ => Error::FileIo {
            path: path.to_path_buf(),
            source,
        },
    }
}

/// The process working directory in its physical form plus the logical
/// (`$PWD`) spelling when that names the same directory.
///
/// Injected into [`WorkspaceRoots::from_configured_with`] so tests can drive
/// both spellings without changing the real environment.
#[derive(Debug, Clone)]
pub struct ProcessCwd {
    physical: PathBuf,
    logical: Option<PathBuf>,
}

impl ProcessCwd {
    /// Reads the current directory and `$PWD` from the process environment.
    pub(crate) fn current() -> Result<Self, Error> {
        let physical = std::env::current_dir().map_err(Error::Io)?;
        Ok(Self::new(physical, std::env::var_os("PWD")))
    }

    /// Pairs `physical` with `pwd`, which is accepted only when it is
    /// absolute and names the same directory; a forged or stale value is
    /// ignored.
    pub(crate) fn new(physical: PathBuf, pwd: Option<OsString>) -> Self {
        let logical = pwd.map(PathBuf::from).filter(|pwd| {
            pwd.is_absolute()
                && matches!(
                    (dunce::canonicalize(pwd), dunce::canonicalize(&physical)),
                    (Ok(a), Ok(b)) if a == b
                )
        });
        Self { physical, logical }
    }
}

/// Canonicalizes `probe` (resolved through the process working directory when
/// relative) and returns the canonical path, reporting a failure against the
/// root entry as `written` and the `base_dir` it was resolved relative to.
///
/// # Errors
///
/// Returns [`Error::Config`] when `probe` cannot be canonicalized.
pub fn probe_root(written: &Path, base_dir: &Path, probe: &Path) -> Result<PathBuf, Error> {
    dunce::canonicalize(probe).map_err(|source| {
        ConfigError::UnresolvableWorkspaceRoot {
            written: written.to_path_buf(),
            base_dir: base_dir.to_path_buf(),
            probe: probe.to_path_buf(),
            source,
        }
        .into()
    })
}

/// Join a relative `root` onto `base_dir`, correctly handling a root that
/// [`Path::is_relative`] classifies `true` yet still carries a leading
/// [`Component::Prefix`] and/or [`Component::RootDir`] -- on Windows,
/// `is_absolute()` requires *both* a prefix and a root, so two distinct
/// shapes are `is_relative() == true` despite being (partially) rooted:
/// - no prefix, has root (e.g. `\workspace`) -- rooted on whichever drive is
///   current.
/// - has prefix, no root (e.g. `C:workspace`) -- drive-relative, resolved
///   against that drive's own current directory.
///
/// Plain `base_dir.join(root)` would hit [`PathBuf::push`]'s documented
/// special cases for both shapes, each discarding some or all of `base_dir`.
/// Skipping any leading `Prefix`/`RootDir` components before joining
/// sidesteps both: only the ordinary relative tail is ever appended to
/// `base_dir`. Detected via `Component` iteration (not `#[cfg(windows)]`),
/// so the logic is exercised by a unit test on any host -- see `#348`.
pub fn join_relative_root(base_dir: &Path, root: &Path) -> PathBuf {
    let mut joined = base_dir.to_path_buf();
    joined.extend(
        root.components()
            .skip_while(|c| matches!(c, Component::Prefix(_) | Component::RootDir)),
    );
    joined
}

/// The `file:` path of `uri` when it is absolute and free of `.`/`..`
/// components (a prefix match would otherwise let `/ws/../etc` pass for `/ws`).
fn plain_absolute_path(uri: &Uri) -> Option<PathBuf> {
    let path = uri_to_path(uri)?;
    let plain = path.is_absolute()
        && !path
            .components()
            .any(|c| matches!(c, Component::CurDir | Component::ParentDir));
    plain.then_some(path)
}

/// Decodes the `%XX` escapes of a URL path; `None` unless the result is UTF-8.
fn percent_decode(path: &str) -> Option<String> {
    let hex = |byte: u8| char::from(byte).to_digit(16);
    let mut rest = path.as_bytes();
    let mut decoded = Vec::with_capacity(rest.len());
    while let Some((&byte, tail)) = rest.split_first() {
        let escaped = match (byte, tail) {
            (b'%', &[high, low, ..]) => hex(high).zip(hex(low)),
            _ => None,
        };
        if let Some((high, low)) = escaped {
            decoded.push(u8::try_from((high << 4) | low).ok()?);
            rest = tail.get(2..)?;
        } else {
            decoded.push(byte);
            rest = tail;
        }
    }
    String::from_utf8(decoded).ok()
}

/// The URL `file://localhost/...` normalizes the `localhost` authority away, so
/// the host is read from the text and the rest is parsed as an authority-free URL.
fn split_localhost(uri: &str) -> Option<Url> {
    const PREFIX: &str = "file://localhost/";
    let (head, rest) = uri.split_at_checked(PREFIX.len())?;
    head.eq_ignore_ascii_case(PREFIX)
        .then(|| Url::parse(&format!("file:///{rest}")).ok())?
}

/// The host (lowercased) and decoded Win32 components, share name first, of a
/// `file://host/...` URI text, on every platform and without filesystem access.
///
/// `file://localhost/...` yields the host `localhost`. `None` without a host,
/// and for a path with a component that could climb (`.` or `..`, also with
/// trailing dots and spaces), name a drive or an alternate data stream (`:`), or
/// form a verbatim or device prefix (`?`, `.`).
pub(super) fn share_components(uri: &str) -> Option<(String, Vec<String>)> {
    let (host, url) = if let Some(url) = split_localhost(uri) {
        ("localhost".to_owned(), url)
    } else {
        let url = Url::parse(uri).ok()?;
        let host = url.host_str().filter(|host| !host.is_empty())?.to_owned();
        (host, url)
    };
    if url.scheme() != "file" {
        return None;
    }
    let decoded = percent_decode(url.path())?;
    let components: Vec<String> = decoded
        .split(['\\', '/'])
        .filter(|component| !component.is_empty())
        .map(|component| {
            let escapes = component.trim_end_matches(['.', ' ']).is_empty()
                || component.contains([':', '?', '\0']);
            (!escapes).then(|| component.to_owned())
        })
        .collect::<Option<_>>()?;
    (!components.is_empty()).then(|| (host.to_ascii_lowercase(), components))
}

/// The server and the components (share name first) of a UNC root, in plain or
/// verbatim form; parsed from the text so it works on every platform.
fn unc_root(root: &Path) -> Option<(&str, Vec<&str>)> {
    let text = root.to_str()?;
    let rest = text.strip_prefix(r"\\?\UNC\").or_else(|| {
        text.strip_prefix(r"\\")
            .filter(|rest| !rest.starts_with(['?', '.']))
    })?;
    let mut parts = rest.split(['\\', '/']).filter(|part| !part.is_empty());
    Some((parts.next()?, parts.collect()))
}

/// The simplified, lexically normalized form an alias is stored (and
/// verified) in; `None` for a relative or empty alias.
fn stored_alias_form(alias: &Path) -> Option<PathBuf> {
    if !alias.is_absolute() {
        return None;
    }
    let form = lexically_normalize(dunce::simplified(alias));
    (!form.is_empty()).then_some(form)
}

/// One configured root: its canonical form plus the pre-canonical spellings
/// a client may name it by.
struct ResolvedRoot {
    canonical: PathBuf,
    aliases: Vec<PathBuf>,
}

impl ResolvedRoot {
    /// Refuses a root that exists and is not a directory: every file would be
    /// reported as outside the workspace.
    fn require_directory(written: &Path, canonical: &Path) -> Result<(), Error> {
        if canonical.metadata().is_ok_and(|meta| !meta.is_dir()) {
            return Err(ConfigError::WorkspaceRootNotDirectory {
                root: written.to_path_buf(),
            }
            .into());
        }
        Ok(())
    }

    fn from_absolute(root: &Path) -> Result<Self, Error> {
        let canonical = dunce::canonicalize(root).unwrap_or_else(|source| {
            warn!(
                path = %root.display(),
                error = %source,
                "Failed to canonicalize absolute workspace root, using non-canonical path"
            );
            canonicalize_existing_prefix(root, &canonicalize_on_disk)
                .unwrap_or_else(|_| root.to_path_buf())
        });
        Self::require_directory(root, &canonical)?;
        Ok(Self {
            canonical,
            aliases: vec![root.to_path_buf()],
        })
    }

    fn from_relative(root: &Path, cwd: &ProcessCwd) -> Result<Self, Error> {
        let joined = join_relative_root(&cwd.physical, root);
        let canonical = probe_root(root, &cwd.physical, &joined)?;
        Self::require_directory(root, &canonical)?;
        let mut aliases = vec![joined];
        aliases.extend(
            cwd.logical
                .as_deref()
                .map(|logical| join_relative_root(logical, root)),
        );
        Ok(Self { canonical, aliases })
    }

    fn from_cwd(cwd: &ProcessCwd) -> Self {
        let canonical = dunce::canonicalize(&cwd.physical).unwrap_or_else(|e| {
            warn!(
                path = %cwd.physical.display(),
                error = %e,
                "Failed to canonicalize workspace base directory, using non-canonical absolute path"
            );
            cwd.physical.clone()
        });
        info!(
            path = %canonical.display(),
            "Using workspace base directory as root"
        );
        let mut aliases = vec![cwd.physical.clone()];
        aliases.extend(cwd.logical.clone());
        Self { canonical, aliases }
    }

    /// Aliases whose stored form still resolves to this root's canonical
    /// path. An alias that climbs out through a symlink (`link/..`) would
    /// otherwise admit an unrelated tree and let `FileIo` errors probe it.
    fn verified_aliases(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.aliases.iter().filter_map(|alias| {
            let form = stored_alias_form(alias)?;
            if form == self.canonical
                || canonicalize_existing_prefix(&form, &canonicalize_on_disk)
                    .is_ok_and(|real| real == self.canonical)
            {
                Some(form)
            } else {
                debug!(
                    alias = %form.display(),
                    canonical = %self.canonical.display(),
                    "dropping workspace root alias that does not resolve to the root"
                );
                None
            }
        })
    }
}

/// A symlink found directly under the filesystem root, with its target
/// already resolved lexically against that directory.
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
struct RootLink {
    link: PathBuf,
    target: PathBuf,
}

/// Lists the symlinks directly under `links_dir` without following them, so
/// automount or dead network links are never touched. Any I/O error yields
/// an empty list.
#[cfg(unix)]
fn read_root_links(links_dir: &Path) -> Vec<RootLink> {
    let entries = match std::fs::read_dir(links_dir) {
        Ok(entries) => entries,
        Err(err) => {
            tracing::debug!(dir = %links_dir.display(), %err, "cannot list root-level links");
            return Vec::new();
        }
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_symlink()))
        .filter_map(|entry| {
            let link = entry.path();
            let target = std::fs::read_link(&link).ok()?;
            Some(RootLink {
                target: lexically_normalize(&links_dir.join(target)),
                link,
            })
        })
        .collect()
}

/// Candidate aliases of `roots` that differ only by a root-level symlink whose
/// target is a component prefix of the root. Unverified: callers must check
/// `canonicalize(alias) == root`.
#[cfg(unix)]
fn system_symlink_aliases(roots: &[PathBuf], links: &[RootLink]) -> Vec<(PathBuf, PathBuf)> {
    let mut candidates = Vec::new();
    for root in roots {
        for RootLink { link, target } in links {
            if let Ok(rest) = root.strip_prefix(target) {
                candidates.push((link.join(rest), root.clone()));
            }
        }
    }
    candidates
}

/// Aliases of `roots` through symlinks directly under `links_dir`, each
/// verified to canonicalize back to its own root.
#[cfg(unix)]
fn verified_system_aliases(links_dir: &Path, roots: &[PathBuf]) -> Vec<PathBuf> {
    system_symlink_aliases(roots, &read_root_links(links_dir))
        .into_iter()
        .filter(|(alias, root)| dunce::canonicalize(alias).is_ok_and(|real| &real == root))
        .map(|(alias, _)| alias)
        .collect()
}

/// A client path that passed workspace validation: lexically admitted and
/// canonicalized under a canonical root.
///
/// The field is private and the only constructors are
/// [`WorkspaceRoots::validate`] and [`WorkspaceRoots::validate_blocking`], so
/// a function taking a `WorkspacePath` knows the path was checked once and
/// need not canonicalize it again.
///
/// # Examples
///
/// ```
/// use mcpls_core::bridge::{ClientPath, WorkspaceRoots};
/// use mcpls_core::config::ConfiguredRoot;
///
/// let dir = std::env::temp_dir();
/// let roots = WorkspaceRoots::from_configured(&[ConfiguredRoot::new(dir.clone())?])?;
/// let path = roots.validate_blocking(&ClientPath::try_from(dir.clone())?)?;
/// assert!(path.as_path().is_absolute());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkspacePath(PathBuf);

impl WorkspacePath {
    /// The canonical path.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    /// The canonical path, by value.
    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }

    /// Wraps `path` without validating it, for tests that open files directly.
    #[cfg(test)]
    pub(crate) const fn for_test(path: PathBuf) -> Self {
        Self(path)
    }
}

impl AsRef<Path> for WorkspacePath {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

/// The canonical workspace roots plus the lexical aliases they may be named by.
///
/// A path is admitted by [`WorkspaceRoots::validate`] only if it passes the
/// lexical pre-check against the canonical roots and their aliases (configured
/// form, logical `$PWD`) *and* its physical, canonical form lies under a
/// canonical root; the aliases only widen the pre-check.
///
/// Cheap to clone (both lists are shared). Fields are private so every
/// instance upholds the invariants: aliases are absolute, simplified,
/// lexically normalized and distinct from the canonical roots.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceRoots {
    canonical: Arc<[PathBuf]>,
    aliases: Arc<[PathBuf]>,
}

impl WorkspaceRoots {
    /// Builds a root set from already-canonical roots and extra lexical aliases.
    ///
    /// Performs no filesystem access and trusts the caller that `canonical`
    /// is canonical. Aliases that are relative, empty after normalization,
    /// duplicated, or equal to a canonical root are dropped.
    fn from_parts(canonical: Vec<PathBuf>, aliases: Vec<PathBuf>) -> Self {
        let mut seen = HashSet::new();
        let canonical: Vec<PathBuf> = canonical
            .into_iter()
            .filter(|root| seen.insert(root.clone()))
            .collect();
        let mut kept: Vec<PathBuf> = Vec::new();
        for alias in aliases {
            let Some(alias) = stored_alias_form(&alias) else {
                continue;
            };
            if canonical.contains(&alias) || kept.contains(&alias) {
                continue;
            }
            kept.push(alias);
        }
        Self {
            canonical: canonical.into(),
            aliases: kept.into(),
        }
    }

    /// The directories untrusted mode treats as the workspace: these roots
    /// when `configured` names some, or, when it is empty and the roots are
    /// only the working directory, [`Self::checkout_scoped`] of them.
    pub(crate) fn untrusted_boundary(
        &self,
        configured: &[ConfiguredRoot],
        home: Option<&Path>,
    ) -> Self {
        if configured.is_empty() {
            self.checkout_scoped(home)
        } else {
            self.clone()
        }
    }

    /// The roots that can plausibly be one checkout: those that are neither
    /// the filesystem root nor `home`.
    ///
    /// For a root that was only defaulted from the working directory, which
    /// is `/` for many GUI clients and often the home directory, treating it
    /// as the analyzed checkout would make every binary under it a workspace
    /// binary.
    pub(crate) fn checkout_scoped(&self, home: Option<&Path>) -> Self {
        let scoped = |path: &Path| path.parent().is_some() && home != Some(path);
        Self::from_parts(
            self.canonical
                .iter()
                .filter(|r| scoped(r))
                .cloned()
                .collect(),
            self.aliases.iter().filter(|a| scoped(a)).cloned().collect(),
        )
    }

    /// The root set of the canonical `folders`, without lexical aliases.
    pub(crate) fn of_canonical(folders: Vec<PathBuf>) -> Self {
        Self::from_parts(folders, Vec::new())
    }

    /// Builds a root set for tests that exercise purely lexical behavior;
    /// the caller vouches for `canonical` and nothing touches the filesystem.
    #[cfg(test)]
    pub(crate) fn for_test(canonical: Vec<PathBuf>, aliases: Vec<PathBuf>) -> Self {
        Self::from_parts(canonical, aliases)
    }

    /// Builds the root set for the `workspace.roots` of a configuration.
    ///
    /// Relative roots are resolved against the process working directory and
    /// must exist; an empty list means the working directory itself. Absolute
    /// roots that cannot be canonicalized (for example a directory created
    /// after startup) fall back to their longest existing prefix. The
    /// configured spelling, the working-directory spelling and the logical
    /// `$PWD` spelling are kept as aliases, but only when they verifiably
    /// resolve to the same root, so a client naming a root the way it was
    /// configured (for example a `/var` temp dir that canonicalizes to
    /// `/private/var`) is still admitted.
    ///
    /// The working directory is read only when a root needs it, so a
    /// fully-absolute list does not fail startup over an unreadable cwd.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Config`] for a relative root that cannot be
    /// canonicalized or for a root that exists and is not a directory, and
    /// [`Error::Io`] when the working directory is needed
    /// but unreadable.
    ///
    /// # Examples
    ///
    /// ```
    /// use mcpls_core::bridge::WorkspaceRoots;
    /// use mcpls_core::config::ConfiguredRoot;
    ///
    /// let roots = WorkspaceRoots::from_configured(&[ConfiguredRoot::new(std::env::temp_dir())?])?;
    /// assert!(!roots.is_empty());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn from_configured(roots: &[ConfiguredRoot]) -> Result<Self, Error> {
        Self::from_configured_with(roots, ProcessCwd::current)
    }

    /// Test-only [`Self::from_configured`] over plain paths.
    #[cfg(test)]
    pub(crate) fn from_paths<P: AsRef<Path>>(roots: &[P]) -> Result<Self, Error> {
        Self::from_paths_with(roots, ProcessCwd::current)
    }

    /// Test-only [`Self::from_configured_with`] over plain paths.
    #[cfg(test)]
    pub(crate) fn from_paths_with<P: AsRef<Path>>(
        roots: &[P],
        cwd: impl FnOnce() -> Result<ProcessCwd, Error>,
    ) -> Result<Self, Error> {
        let roots: Vec<ConfiguredRoot> = roots
            .iter()
            .map(|root| ConfiguredRoot::new(root.as_ref()).expect("test root"))
            .collect();
        Self::from_configured_with(&roots, cwd)
    }

    pub(crate) fn from_configured_with(
        roots: &[ConfiguredRoot],
        cwd: impl FnOnce() -> Result<ProcessCwd, Error>,
    ) -> Result<Self, Error> {
        let needs_cwd = roots.is_empty() || roots.iter().any(|root| root.as_path().is_relative());
        let cwd = needs_cwd.then(cwd).transpose()?;

        let resolved = match &cwd {
            Some(cwd) if roots.is_empty() => vec![ResolvedRoot::from_cwd(cwd)],
            _ => roots
                .iter()
                .map(|root| match &cwd {
                    Some(cwd) if root.as_path().is_relative() => {
                        ResolvedRoot::from_relative(root.as_path(), cwd)
                    }
                    _ => ResolvedRoot::from_absolute(root.as_path()),
                })
                .collect::<Result<Vec<_>, Error>>()?,
        };

        let aliases = resolved
            .iter()
            .flat_map(ResolvedRoot::verified_aliases)
            .collect();
        let canonical = resolved.into_iter().map(|root| root.canonical).collect();
        Ok(Self::from_parts(canonical, aliases).with_system_aliases())
    }

    /// Adds aliases that differ from a canonical root only through a
    /// root-level system symlink (`/tmp`, `/var` on macOS), discovered once
    /// from `/`. Each alias is verified to canonicalize to its own root, so
    /// the admitted file set never widens. No-op on non-Unix platforms.
    #[cfg(unix)]
    #[must_use]
    fn with_system_aliases(self) -> Self {
        self.with_system_aliases_in(Path::new("/"))
    }

    /// Non-Unix platforms have no root-level system symlinks to admit.
    #[cfg(not(unix))]
    #[must_use]
    const fn with_system_aliases(self) -> Self {
        self
    }

    #[cfg(unix)]
    fn with_system_aliases_in(self, links_dir: &Path) -> Self {
        let extra = verified_system_aliases(links_dir, &self.canonical);
        let aliases = self.aliases.iter().cloned().chain(extra).collect();
        Self::from_parts(self.canonical.to_vec(), aliases)
    }

    /// Validates a client path against the roots, canonicalizing it on the
    /// blocking pool so a slow filesystem cannot stall a runtime worker.
    ///
    /// See [`Self::validate_blocking`] for the checks and errors.
    ///
    /// # Errors
    ///
    /// As [`Self::validate_blocking`], plus [`Error::TaskFailed`] when the
    /// runtime shuts down and cancels the blocking task.
    pub async fn validate(&self, path: &ClientPath) -> Result<WorkspacePath, Error> {
        self.lexical_gate(path)?;
        let roots = self.clone();
        let path = path.clone();
        on_blocking_pool(BackgroundTask::PathValidation, move || {
            roots.canonical_gate(&path)
        })
        .await?
    }

    /// Validates a client path against the roots on the calling thread.
    ///
    /// The lexical check (absolute, `.`/`..` resolved, against the canonical
    /// roots and their aliases) is only a pre-filter: it rejects an
    /// out-of-workspace path without touching the filesystem and can only
    /// reject, never accept. The decision that counts uses the physical
    /// path: the original path is canonicalized (so `..` after a symlink is
    /// resolved against the real directory) and that canonical form must lie
    /// under a canonical root. The returned path is the canonical one.
    ///
    /// Touches the filesystem; async callers use [`Self::validate`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::NoWorkspaceRoots`] if no root is configured -- fails
    /// closed rather than allowing unrestricted access -- and
    /// [`Error::PathOutsideWorkspace`] if the path is outside every root.
    /// When the lexical check admitted the path but it cannot be
    /// canonicalized, [`Error::FileIo`] is returned (for example it does not
    /// exist), or [`Error::MalformedPath`] when the path itself is malformed
    /// (it runs through a regular file, or has an invalid or over-long name).
    pub fn validate_blocking(&self, path: &ClientPath) -> Result<WorkspacePath, Error> {
        self.lexical_gate(path)?;
        self.canonical_gate(path)
    }

    fn lexical_gate(&self, path: &ClientPath) -> Result<(), Error> {
        let path = path.as_path();
        if self.is_empty() {
            return Err(Error::NoWorkspaceRoots(path.to_path_buf()));
        }
        let absolute = std::path::absolute(path).map_err(|source| path_io_error(path, source))?;
        let normalized = lexically_normalize(dunce::simplified(&absolute));
        self.admits_lexically(&normalized)
            .ok_or_else(|| Error::PathOutsideWorkspace(path.to_path_buf()))
    }

    fn canonical_gate(&self, path: &ClientPath) -> Result<WorkspacePath, Error> {
        let path = path.as_path();
        let canonical = dunce::canonicalize(path).map_err(|source| path_io_error(path, source))?;
        if self.contains_canonical(&canonical) {
            Ok(WorkspacePath(canonical))
        } else {
            Err(Error::PathOutsideWorkspace(path.to_path_buf()))
        }
    }

    /// The canonical roots, in configuration order.
    #[must_use]
    pub fn canonical(&self) -> &[PathBuf] {
        &self.canonical
    }

    /// Whether no root is configured (path validation then fails closed).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.canonical.is_empty()
    }

    /// Whether `uri` names an absolute, `.`/`..`-free `file:` path lying under
    /// a canonical root or one of its aliases, compared with the platform's
    /// lenient case rule.
    ///
    /// A lexical **pre-filter**, never a trust boundary: it neither touches
    /// the filesystem nor resolves symlinks, and on case-insensitive
    /// platforms it folds case. It suits callers that either follow it with a
    /// canonical check (the diagnostics pump, via
    /// `PublishedPathResolver::resolve_batch`) or only annotate (the advisory
    /// `out_of_workspace` flag). Anything that writes through a
    /// server-supplied URI must use [`Self::edit_uri_verdict`] instead.
    /// Read-only navigation results are deliberately not filtered (standard
    /// library and dependency locations are legitimately outside); opening
    /// such a path still goes through the inbound [`Self::validate`] gate. Empty roots admit nothing.
    pub(crate) fn admits_uri(&self, uri: &Uri) -> bool {
        plain_absolute_path(uri).is_some_and(|path| self.admits_lexically(&path))
    }

    /// The `\\server\share\...` path of a `file://server/share/...` URL that
    /// lies under a canonical network-share root; `None` for any other URL.
    ///
    /// Purely lexical, so a server-supplied host is never contacted unless the
    /// workspace itself is on that share. Like [`Self::admits_uri`] it is a
    /// pre-filter: the caller re-checks the canonical result.
    pub(crate) fn share_path_of(&self, uri: &str) -> Option<PathBuf> {
        let (host, components) = share_components(uri)?;
        let matches_root =
            |(server, parts): (&str, Vec<&str>)| {
                server.eq_ignore_ascii_case(&host)
                    && !parts.is_empty()
                    && parts.len() <= components.len()
                    && parts.iter().zip(&components).enumerate().all(
                        |(index, (&root, component))| {
                            // The share name is case-insensitive, as in `prefix_eq`.
                            if index == 0 || cfg!(windows) {
                                root.eq_ignore_ascii_case(component)
                            } else {
                                root == component
                            }
                        },
                    )
            };
        self.canonical
            .iter()
            .filter_map(|root| unc_root(root))
            .any(matches_root)
            .then(|| PathBuf::from(format!(r"\\{host}\{}", components.join(r"\"))))
    }

    fn share_path_of_uri(&self, uri: &Uri) -> Option<PathBuf> {
        self.share_path_of(uri.as_ref())
    }

    /// The path to canonicalize for a URI a server published: a local path, or
    /// one [`Self::share_path_of`] accepts.
    pub(crate) fn publication_path(&self, uri: &Uri) -> Option<PathBuf> {
        uri_to_path(uri).or_else(|| self.share_path_of_uri(uri))
    }

    /// [`Self::admits_uri`], extended to files on a network-share root.
    pub(crate) fn admits_publication(&self, uri: &Uri) -> bool {
        self.admits_uri(uri) || self.share_path_of_uri(uri).is_some()
    }

    /// Whether `uri` may be written through on behalf of a server.
    ///
    /// Stricter than [`Self::admits_uri`]: the path must lie under a canonical
    /// root or alias by exact component comparison (no case folding), *and*
    /// its canonical form (longest existing prefix resolved, so a symlink
    /// pointing out of the workspace or a retargeted alias is seen through)
    /// must lie under a canonical root. Aliases are only a spelling aid here.
    /// A path with a name the filesystem rejects is
    /// [`EditUriVerdict::InvalidPath`], not outside the workspace.
    /// Canonicalization runs on the blocking pool.
    pub(crate) async fn edit_uri_verdict(&self, uri: &Uri) -> EditUriVerdict {
        let Some(path) = plain_absolute_path(uri) else {
            return EditUriVerdict::OutOfWorkspace;
        };
        if !self.admits_with(&path, CaseRule::Exact) {
            return EditUriVerdict::OutOfWorkspace;
        }
        let resolved = on_blocking_pool(BackgroundTask::EditPathCheck, move || {
            canonicalize_existing_prefix(&path, &canonicalize_on_disk)
        })
        .await;
        match resolved {
            Ok(Ok(canonical)) if self.contains_canonical(&canonical) => EditUriVerdict::Admitted,
            Ok(Err(Unresolved::InvalidName(_))) => EditUriVerdict::InvalidPath,
            Ok(_) => EditUriVerdict::OutOfWorkspace,
            Err(error) => {
                tracing::warn!(
                    error = %ErrorChain(&error),
                    uri = uri.as_ref(),
                    "dropping the edit"
                );
                EditUriVerdict::OutOfWorkspace
            }
        }
    }

    /// Whether a file operation on `uri` would touch a protected path: a
    /// configured root or an ancestor of one, or anything at or below a
    /// `.git` entry of a root. Both the written path and its canonical form
    /// (longest existing prefix resolved) are checked; a path that cannot be
    /// resolved counts as protected. Resolution runs on the blocking pool.
    pub(crate) async fn protects(&self, uri: &Uri) -> bool {
        let Some(path) = plain_absolute_path(uri) else {
            return true;
        };
        let roots = self.clone();
        on_blocking_pool(BackgroundTask::EditPathCheck, move || {
            roots.protects_path(&path)
        })
        .await
        .unwrap_or(true)
    }

    fn protects_path(&self, path: &Path) -> bool {
        let Ok(resolved) = canonicalize_existing_prefix(path, &canonicalize_on_disk) else {
            return true;
        };
        [path, resolved.as_path()].into_iter().any(|candidate| {
            self.canonical
                .iter()
                .chain(self.aliases.iter())
                .any(|root| {
                    is_within(root, candidate, CaseRule::LEXICAL)
                        || strip_root(candidate, root, CaseRule::LEXICAL).is_some_and(|below| {
                            below
                                .components()
                                .any(|part| part.as_os_str().eq_ignore_ascii_case(".git"))
                        })
                })
        })
    }

    /// Whether the absolute, lexically normalized `path` lies under a
    /// canonical root or one of its aliases (lenient case rule). Never touches
    /// the filesystem.
    pub(crate) fn admits_lexically(&self, normalized: &Path) -> bool {
        self.admits_with(normalized, CaseRule::LEXICAL)
    }

    fn admits_with(&self, path: &Path, rule: CaseRule) -> bool {
        self.canonical
            .iter()
            .chain(self.aliases.iter())
            .any(|root| is_within(path, root, rule))
    }

    /// Whether `path`, resolved through its longest existing prefix, lies under
    /// a canonical root. A path that cannot be resolved counts as inside, so a
    /// caller excluding workspace paths fails closed.
    pub(crate) fn contains_resolved_prefix(&self, path: &Path) -> bool {
        canonicalize_existing_prefix(path, &canonicalize_on_disk)
            .map_or(true, |canonical| self.contains_canonical(&canonical))
    }

    /// The canonical root the canonical `path` lies under, if any.
    pub(crate) fn canonical_root_of(&self, path: &Path) -> Option<&Path> {
        self.split_under_root(path).map(|(root, _)| root)
    }

    /// The canonical root the canonical `path` lies under and the remainder
    /// below it, from one component walk.
    pub(crate) fn split_under_root<'r, 'p>(
        &'r self,
        path: &'p Path,
    ) -> Option<(&'r Path, &'p Path)> {
        self.canonical
            .iter()
            .map(PathBuf::as_path)
            .find_map(|root| {
                strip_root(path, root, CaseRule::Exact).map(|relative| (root, relative))
            })
    }

    /// Whether the canonical `path` lies under a canonical root.
    pub(crate) fn contains_canonical(&self, path: &Path) -> bool {
        self.canonical_root_of(path).is_some()
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use super::*;

    /// An absolute path for the host platform (`/p` on Unix, `C:\p` on Windows).
    fn abs(path: &str) -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(format!("C:{}", path.replace('/', "\\")))
        } else {
            PathBuf::from(path)
        }
    }

    fn file_uri(path: &str) -> Uri {
        let prefix = if cfg!(windows) {
            "file:///C:"
        } else {
            "file://"
        };
        Uri::from(format!("{prefix}{path}").as_str())
    }

    fn resolve_in(roots: &[PathBuf], base: &Path) -> Result<WorkspaceRoots, Error> {
        WorkspaceRoots::from_paths_with(roots, || Ok(ProcessCwd::new(base.to_path_buf(), None)))
    }

    #[cfg(unix)]
    fn resolve_in_with_pwd(
        roots: &[PathBuf],
        base: &Path,
        pwd: &Path,
    ) -> Result<WorkspaceRoots, Error> {
        WorkspaceRoots::from_paths_with(roots, || {
            Ok(ProcessCwd::new(
                base.to_path_buf(),
                Some(pwd.as_os_str().to_owned()),
            ))
        })
    }

    fn canonical_tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(dir.path()).unwrap();
        (dir, base)
    }

    #[test]
    fn a_root_listed_twice_is_one_root() {
        let dir = tempfile::TempDir::new().unwrap();
        let listed = [dir.path().to_path_buf(), dir.path().to_path_buf()];

        let roots = WorkspaceRoots::from_paths(&listed).unwrap();

        assert_eq!(roots.canonical().len(), 1);
    }

    #[test]
    fn test_checkout_scoped_drops_the_filesystem_root_and_home() {
        let (home, project) = (abs("/home/me"), abs("/home/me/project"));
        let roots = WorkspaceRoots::for_test(vec![abs("/"), home.clone(), project.clone()], vec![]);

        let scoped = roots.checkout_scoped(Some(&home));

        assert_eq!(scoped.canonical(), [project]);
        assert_eq!(roots.checkout_scoped(None).canonical().len(), 2);
    }

    #[test]
    fn test_lexically_normalize_resolves_dots() {
        assert_eq!(
            lexically_normalize(Path::new("/ws/./a/../b")),
            PathBuf::from("/ws/b")
        );
    }

    #[test]
    fn test_lexically_normalize_never_rises_above_root() {
        assert_eq!(
            lexically_normalize(Path::new("/ws/../../etc")),
            PathBuf::from("/etc")
        );
    }

    #[test]
    fn test_from_parts_drops_relative_duplicate_and_canonical_aliases() {
        let roots = WorkspaceRoots::for_test(
            vec![abs("/real")],
            vec![
                PathBuf::from("relative"),
                abs("/real"),
                abs("/alias"),
                abs("/alias/./"),
            ],
        );
        assert_eq!(roots.aliases.len(), 1);
    }

    #[test]
    fn test_admits_lexically_alias_and_canonical() {
        let roots = WorkspaceRoots::for_test(vec![abs("/real/ws")], vec![abs("/alias/ws")]);
        assert!(roots.admits_lexically(&abs("/real/ws/a.rs")));
        assert!(roots.admits_lexically(&abs("/alias/ws/a.rs")));
        assert!(!roots.admits_lexically(&abs("/other/a.rs")));
        assert!(!roots.admits_lexically(&abs("/real/wsx/a.rs")));
    }

    #[test]
    fn test_empty_roots_admit_nothing() {
        let roots = WorkspaceRoots::default();
        assert!(roots.is_empty());
        assert!(!roots.admits_lexically(Path::new("/a")));
        assert!(!roots.admits_uri(&file_uri("/anywhere/at/all.rs")));
    }

    #[test]
    fn test_admits_uri_under_root_and_alias() {
        let roots = WorkspaceRoots::for_test(vec![abs("/real/ws")], vec![abs("/alias/ws")]);
        assert!(roots.admits_uri(&file_uri("/real/ws/src/main.rs")));
        assert!(roots.admits_uri(&file_uri("/alias/ws/src/main.rs")));
    }

    #[test]
    fn test_admits_uri_rejects_outside_sibling_and_non_file() {
        let roots = WorkspaceRoots::for_test(vec![abs("/ws")], vec![]);
        assert!(!roots.admits_uri(&file_uri("/etc/passwd")));
        assert!(!roots.admits_uri(&file_uri("/ws2/a.rs")));
        assert!(!roots.admits_uri(&Uri::from("untitled:Untitled-1")));
    }

    /// `Path::starts_with` does not resolve `.`/`..`: without the explicit
    /// check `file:///ws/../etc/passwd` would pass for `/ws`.
    #[test]
    fn test_admits_uri_rejects_dot_components() {
        let roots = WorkspaceRoots::for_test(vec![abs("/ws")], vec![]);
        assert!(!roots.admits_uri(&file_uri("/ws/../../etc/passwd")));
    }

    #[test]
    fn test_canonicalize_existing_prefix_handles_missing_tail() {
        let dir = tempfile::tempdir().unwrap();
        let canonical = dunce::canonicalize(dir.path()).unwrap();
        let result =
            canonicalize_existing_prefix(&dir.path().join("gone/x.rs"), &canonicalize_on_disk)
                .unwrap();
        assert_eq!(result, canonical.join("gone/x.rs"));
    }

    fn invalid_filename_from(
        failing: usize,
    ) -> (
        Arc<std::sync::atomic::AtomicUsize>,
        impl Fn(&Path) -> io::Result<PathBuf>,
    ) {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let canon = move |p: &Path| {
            let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match n.cmp(&failing) {
                std::cmp::Ordering::Less => Err(io::Error::from(io::ErrorKind::NotFound)),
                std::cmp::Ordering::Equal => Err(io::Error::from(io::ErrorKind::InvalidFilename)),
                std::cmp::Ordering::Greater => Ok(p.to_path_buf()),
            }
        };
        (calls, canon)
    }

    #[test]
    fn test_canonicalize_existing_prefix_stops_at_an_invalid_name_on_the_leaf() {
        let (calls, canon) = invalid_filename_from(0);
        assert_matches!(
            canonicalize_existing_prefix(Path::new("/a/b/c.rs"), &canon),
            Err(Unresolved::InvalidName(_))
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn test_canonicalize_existing_prefix_stops_at_an_invalid_name_on_an_ancestor() {
        let (calls, canon) = invalid_filename_from(1);
        assert_matches!(
            canonicalize_existing_prefix(Path::new("/a/b/c.rs"), &canon),
            Err(Unresolved::InvalidName(_))
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "no ancestor above the failing one is asked"
        );
    }

    /// Security F1: a symlink below the failing ancestor must not be walked
    /// past and joined lexically into the workspace.
    #[cfg(unix)]
    #[test]
    fn test_path_overflow_above_a_deeper_symlink_is_refused() {
        let (_dir, base) = canonical_tempdir();
        let outside = tempfile::tempdir().unwrap();
        let deep = base.join("d".repeat(200));
        std::fs::create_dir(&deep).unwrap();
        std::os::unix::fs::symlink(outside.path(), deep.join("link")).unwrap();
        let limit = deep.as_os_str().len();
        let overflowing = move |p: &Path| {
            if p.as_os_str().len() > limit {
                Err(io::Error::from(io::ErrorKind::InvalidFilename))
            } else {
                dunce::canonicalize(p)
            }
        };

        let result = canonicalize_existing_prefix(&deep.join("link/secret"), &overflowing);

        assert_matches!(result, Err(Unresolved::InvalidName(_)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_a_300_byte_component_is_invalid_name_and_not_admitted() {
        let (_dir, base) = canonical_tempdir();
        let path = base.join("a".repeat(300)).join("x.rs");

        assert_matches!(
            canonicalize_existing_prefix(&path, &canonicalize_on_disk),
            Err(Unresolved::InvalidName(_))
        );
        let roots = WorkspaceRoots::from_paths(std::slice::from_ref(&base)).unwrap();
        let uri = Uri::from(format!("file://{}", path.display()).as_str());
        assert_eq!(
            roots.edit_uri_verdict(&uri).await,
            EditUriVerdict::InvalidPath
        );
        assert!(roots.contains_resolved_prefix(&path));
    }

    #[test]
    fn test_contains_canonical_is_case_exact() {
        let roots = WorkspaceRoots::for_test(vec![PathBuf::from("/Real")], vec![]);
        assert!(roots.contains_canonical(Path::new("/Real/a")));
        assert!(!roots.contains_canonical(Path::new("/real/a")));
    }

    #[cfg(windows)]
    #[test]
    fn test_verbatim_unc_equals_unc() {
        let roots = WorkspaceRoots::for_test(vec![PathBuf::from(r"\\server\share\ws")], vec![]);
        assert!(roots.contains_canonical(Path::new(r"\\?\UNC\server\share\ws\a.rs")));
        assert!(!roots.contains_canonical(Path::new(r"\\?\UNC\server\other\ws\a.rs")));
    }

    #[cfg(windows)]
    #[test]
    fn test_verbatim_disk_equals_disk() {
        let roots = WorkspaceRoots::for_test(vec![PathBuf::from(r"C:\ws")], vec![]);
        assert!(roots.contains_canonical(Path::new(r"\\?\C:\ws\a.rs")));
    }

    #[test]
    fn test_split_under_root_returns_root_and_remainder() {
        let roots = WorkspaceRoots::for_test(vec![abs("/ws")], vec![]);
        let file = abs("/ws/sub/a.rs");

        let (root, relative) = roots.split_under_root(&file).unwrap();

        assert_eq!(root, abs("/ws"));
        assert_eq!(relative, Path::new("sub").join("a.rs"));
        assert_eq!(
            roots.split_under_root(&abs("/ws")).unwrap().1,
            Path::new("")
        );
        assert!(roots.split_under_root(&abs("/wsx/a.rs")).is_none());
        assert!(roots.split_under_root(&abs("/other/a.rs")).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn test_split_under_root_strips_a_verbatim_spelling_of_the_root() {
        let roots = WorkspaceRoots::for_test(vec![PathBuf::from(r"C:\ws")], vec![]);
        let long = format!(r"\\?\C:\ws\{}\a.rs", "d".repeat(300));

        let (root, relative) = roots.split_under_root(Path::new(&long)).unwrap();

        assert_eq!(root, Path::new(r"C:\ws"));
        assert_eq!(relative, Path::new(&format!(r"{}\a.rs", "d".repeat(300))));
    }

    #[cfg(windows)]
    #[test]
    fn test_split_under_root_strips_a_verbatim_unc_spelling_of_the_root() {
        let roots = WorkspaceRoots::for_test(vec![PathBuf::from(r"\\server\share\ws")], vec![]);

        let (_, relative) = roots
            .split_under_root(Path::new(r"\\?\UNC\server\share\ws\sub\a.rs"))
            .unwrap();

        assert_eq!(relative, Path::new(r"sub\a.rs"));
    }

    #[cfg(windows)]
    #[test]
    fn test_admits_uri_accepts_verbatim_prefix_root() {
        let roots = WorkspaceRoots::for_test(vec![PathBuf::from(r"\\?\C:\ws")], vec![]);
        assert!(roots.admits_uri(&Uri::from("file:///C:/ws/a.rs")));
    }

    #[test]
    fn test_from_configured_absolute_missing_root_keeps_alias() {
        let (_dir, base) = canonical_tempdir();
        let missing = base.join("missing");
        let roots = resolve_in(std::slice::from_ref(&missing), &base).unwrap();
        assert_eq!(roots.canonical(), std::slice::from_ref(&missing));
        assert!(roots.admits_lexically(&missing.join("a.rs")));
    }

    #[test]
    fn test_from_configured_rejects_nonexistent_relative_path() {
        let (_dir, base) = canonical_tempdir();

        let err = resolve_in(&[PathBuf::from("missing")], &base).unwrap_err();

        let Error::Config(config_err) = err else {
            panic!("expected Config, got {err:?}");
        };
        let message = config_err.to_string();
        assert!(message.contains("workspace root 'missing'"));
        assert!(message.contains(&base.display().to_string()));
    }

    #[test]
    fn test_from_configured_rejects_a_root_naming_a_file() {
        let (_dir, base) = canonical_tempdir();
        std::fs::write(base.join("Cargo.toml"), "").unwrap();

        for root in [base.join("Cargo.toml"), PathBuf::from("Cargo.toml")] {
            let err = resolve_in(std::slice::from_ref(&root), &base).unwrap_err();

            assert!(
                err.to_string().contains("is not a directory"),
                "{root:?}: {err}"
            );
        }
    }

    #[test]
    fn test_from_configured_surfaces_unreadable_cwd_only_when_needed() {
        let (_dir, base) = canonical_tempdir();
        let broken = || Err(Error::Io(std::io::Error::other("cwd gone")));

        assert_matches!(
            WorkspaceRoots::from_configured_with(&[], broken),
            Err(Error::Io(_))
        );
        assert_matches!(
            WorkspaceRoots::from_paths_with(&[PathBuf::from("rel")], broken),
            Err(Error::Io(_))
        );
        assert!(WorkspaceRoots::from_paths_with(&[base], broken).is_ok());
    }

    /// #234 round-3 regression: a symlinked workspace root must canonicalize
    /// to its real path, matching what LSP servers report in diagnostics,
    /// while its configured spelling stays admitted as an alias.
    #[cfg(unix)]
    #[test]
    fn test_from_configured_symlinked_root_keeps_alias() {
        let (_dir, base) = canonical_tempdir();
        let real = base.join("real");
        std::fs::create_dir(&real).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let roots = resolve_in(std::slice::from_ref(&link), &base).unwrap();

        assert_eq!(roots.canonical(), std::slice::from_ref(&real));
        assert!(roots.admits_lexically(&link.join("a.rs")));
        assert!(roots.admits_lexically(&real.join("a.rs")));
        assert!(!roots.admits_lexically(&base.join("other/a.rs")));
    }

    #[test]
    fn test_from_configured_empty_returns_cwd() {
        let (_dir, base) = canonical_tempdir();
        let roots = resolve_in(&[], &base).unwrap();
        assert_eq!(roots.canonical(), [base]);
    }

    #[test]
    fn test_from_configured_preserves_order_and_resolves_relative() {
        let (_dir, base) = canonical_tempdir();
        let absolute = base.join("absolute");
        std::fs::create_dir(&absolute).unwrap();
        std::fs::create_dir_all(base.join("relative/path")).unwrap();

        let roots = resolve_in(&[absolute.clone(), PathBuf::from("relative/path")], &base).unwrap();

        assert_eq!(roots.canonical(), [absolute, base.join("relative/path")]);
    }

    #[test]
    fn test_from_configured_dot_and_parent() {
        let (_dir, parent) = canonical_tempdir();
        let nested = parent.join("nested");
        std::fs::create_dir(&nested).unwrap();

        let dot = resolve_in(&[PathBuf::from(".")], &nested).unwrap();
        let up = resolve_in(&[PathBuf::from("..")], &nested).unwrap();

        assert_eq!(dot.canonical(), [nested]);
        assert_eq!(up.canonical(), [parent]);
    }

    #[test]
    fn test_from_configured_unicode_and_spaces() {
        let (_dir, base) = canonical_tempdir();
        let config_roots = [
            PathBuf::from("workspace/テスト"),
            PathBuf::from("workspace/тест"),
            PathBuf::from("another path/workspace"),
        ];
        for root in &config_roots {
            std::fs::create_dir_all(base.join(root)).unwrap();
        }

        let roots = resolve_in(&config_roots, &base).unwrap();

        let expected: Vec<PathBuf> = config_roots.iter().map(|r| base.join(r)).collect();
        assert_eq!(roots.canonical(), expected);
    }

    /// #348 case 1: a fully-absolute list never reads the working directory.
    #[test]
    fn test_from_configured_ignores_cwd_when_all_absolute() {
        let (_dir, base) = canonical_tempdir();
        let root = base.join("root");
        std::fs::create_dir(&root).unwrap();

        let roots = WorkspaceRoots::from_paths_with(std::slice::from_ref(&root), || {
            panic!("cwd must not be read")
        })
        .unwrap();

        assert_eq!(roots.canonical(), [root]);
    }

    /// #348 case 3 (S2): platform-independent test of the `Component`
    /// stripping; the rooted-without-prefix shape is only `is_relative()` on
    /// Windows, but the helper can be driven directly on any host.
    #[test]
    fn test_join_relative_root_strips_leading_root_and_prefix_components() {
        let base = Path::new("/base/dir");

        assert_eq!(
            join_relative_root(base, Path::new("/workspace")),
            PathBuf::from("/base/dir/workspace")
        );
        assert_eq!(
            join_relative_root(base, Path::new("/workspace/sub")),
            PathBuf::from("/base/dir/workspace/sub")
        );
        assert_eq!(
            join_relative_root(base, Path::new("workspace")),
            PathBuf::from("/base/dir/workspace")
        );
        assert_eq!(
            join_relative_root(base, Path::new("..")),
            PathBuf::from("/base/dir/..")
        );
    }

    /// #348 case 3: `\workspace` is relative on Windows despite being rooted.
    #[cfg(windows)]
    #[test]
    fn test_from_configured_windows_root_without_prefix() {
        let (_dir, base) = canonical_tempdir();
        let nested = base.join("workspace");
        std::fs::create_dir(&nested).unwrap();

        let root = PathBuf::from(r"\workspace");
        assert!(root.is_relative());

        let roots = resolve_in(std::slice::from_ref(&root), &base).unwrap();
        assert_eq!(roots.canonical(), [nested]);
    }

    /// #348 M2: a drive-relative root (`C:workspace`) is joined under the
    /// base like every other relative root.
    #[cfg(windows)]
    #[test]
    fn test_from_configured_windows_drive_relative_root() {
        let (_dir, base) = canonical_tempdir();
        let nested = base.join("workspace");
        std::fs::create_dir(&nested).unwrap();

        let Some(drive_prefix) = base.components().find_map(|c| match c {
            Component::Prefix(p) => Some(p.as_os_str().to_owned()),
            _ => None,
        }) else {
            panic!("temp dir path should have a Windows drive prefix");
        };
        let mut root = drive_prefix;
        root.push("workspace");
        let root = PathBuf::from(root);
        assert!(root.is_relative());

        let roots = resolve_in(std::slice::from_ref(&root), &base).unwrap();
        assert_eq!(roots.canonical(), [nested]);
    }

    #[cfg(unix)]
    #[test]
    fn test_process_cwd_accepts_pwd_only_when_it_names_the_cwd() {
        let (_dir, base) = canonical_tempdir();
        let link = base.join("link");
        std::os::unix::fs::symlink(&base, &link).unwrap();
        let other = tempfile::TempDir::new().unwrap();
        let logical = |pwd: Option<&std::ffi::OsStr>| {
            ProcessCwd::new(base.clone(), pwd.map(ToOwned::to_owned)).logical
        };

        assert_eq!(logical(Some(link.as_os_str())), Some(link));
        assert_eq!(logical(Some(other.path().as_os_str())), None);
        assert_eq!(logical(Some(std::ffi::OsStr::new("."))), None);
        assert_eq!(logical(None), None);
    }

    #[cfg(unix)]
    #[test]
    fn test_from_configured_relative_root_admits_logical_cwd_spelling() {
        let (_dir, base) = canonical_tempdir();
        let real = base.join("real");
        std::fs::create_dir_all(real.join("rel")).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let roots = resolve_in_with_pwd(&[PathBuf::from("rel")], &real, &link).unwrap();
        assert!(roots.admits_lexically(&link.join("rel/f.rs")));

        let forged = resolve_in_with_pwd(&[PathBuf::from("rel")], &real, &base).unwrap();
        assert!(!forged.admits_lexically(&link.join("rel/f.rs")));
    }

    #[cfg(unix)]
    #[test]
    fn test_from_configured_empty_roots_admit_logical_cwd_spelling() {
        let (_dir, base) = canonical_tempdir();
        let real = base.join("real");
        std::fs::create_dir(&real).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let roots = resolve_in_with_pwd(&[], &real, &link).unwrap();

        assert_eq!(roots.canonical(), [real]);
        assert!(roots.admits_lexically(&link.join("f.rs")));
    }

    /// S2: `link/..` climbs out of the root through a symlink; the alias
    /// would admit an unrelated tree, so it must not be recorded.
    #[cfg(unix)]
    #[test]
    fn test_from_configured_drops_alias_that_climbs_out_through_symlink() {
        let (_dir, base) = canonical_tempdir();
        let data = base.join("data/a/b");
        std::fs::create_dir_all(&data).unwrap();
        let home = base.join("home");
        std::fs::create_dir(&home).unwrap();
        let link = home.join("proj_link");
        std::os::unix::fs::symlink(&data, &link).unwrap();

        let roots = resolve_in(&[link.join("..")], &base).unwrap();

        assert_eq!(roots.canonical(), [base.join("data/a")]);
        assert!(roots.aliases.iter().all(|alias| !alias.starts_with(&home)));
        assert!(!roots.admits_lexically(&home.join("anything")));
    }

    #[cfg(unix)]
    #[test]
    fn test_from_configured_keeps_alias_under_symlinked_ancestor() {
        let (_dir, base) = canonical_tempdir();
        let real = base.join("real");
        std::fs::create_dir_all(real.join("sub")).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let configured = link.join("sub");

        let roots = resolve_in(std::slice::from_ref(&configured), &base).unwrap();

        assert_eq!(roots.canonical(), [real.join("sub")]);
        assert!(roots.admits_lexically(&configured.join("a.rs")));
    }

    #[cfg(not(unix))]
    #[test]
    fn test_from_configured_keeps_absolute_root_as_alias() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().to_path_buf();

        let roots = WorkspaceRoots::from_paths(std::slice::from_ref(&raw)).unwrap();

        assert!(roots.admits_lexically(&raw.join("a.rs")));
    }

    #[cfg(unix)]
    fn fake_root() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(dir.path()).unwrap();
        (dir, base)
    }

    #[cfg(unix)]
    #[test]
    fn test_system_aliases_symlink_table() {
        let (_guard, base) = fake_root();
        let real = base.join("private/tmp/proj");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(base.join("private/tmp"), base.join("tmp")).unwrap();
        std::os::unix::fs::symlink(base.join("private/var"), base.join("var")).unwrap();
        std::os::unix::fs::symlink("private/tmp", base.join("rel")).unwrap();

        let roots =
            WorkspaceRoots::for_test(vec![real.clone()], vec![]).with_system_aliases_in(&base);

        assert!(roots.admits_lexically(&base.join("tmp/proj/a.rs")));
        assert!(roots.admits_lexically(&base.join("rel/proj/a.rs")));
        assert!(!roots.admits_lexically(&base.join("var/proj/a.rs")));
        assert!(!roots.admits_lexically(&base.join("tmp/other/a.rs")));
        assert!(roots.contains_canonical(&real.join("a.rs")));
    }

    #[cfg(unix)]
    #[test]
    fn test_system_aliases_reject_forged_alias() {
        let (_guard, base) = fake_root();
        let real = base.join("p/b/proj");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(base.join("elsewhere/deep")).unwrap();
        std::fs::create_dir_all(base.join("elsewhere/b/proj")).unwrap();
        std::os::unix::fs::symlink(base.join("elsewhere/deep"), base.join("p/a")).unwrap();
        // Lexically `p/a/../b` is `p/b`, physically it is `elsewhere/b`.
        std::os::unix::fs::symlink("p/a/../b", base.join("x")).unwrap();

        let roots = WorkspaceRoots::for_test(vec![real], vec![]).with_system_aliases_in(&base);

        assert!(!roots.admits_lexically(&base.join("x/proj/a.rs")));
    }

    #[cfg(unix)]
    #[test]
    fn test_system_aliases_ignore_file_dangling_and_looping_links() {
        let (_guard, base) = fake_root();
        let real = base.join("gone/proj");
        let file = base.join("file");
        std::fs::write(&file, "").unwrap();
        std::os::unix::fs::symlink(&file, base.join("to_file")).unwrap();
        std::os::unix::fs::symlink(base.join("gone"), base.join("dangling")).unwrap();
        std::os::unix::fs::symlink("loop_b", base.join("loop_a")).unwrap();
        std::os::unix::fs::symlink("loop_a", base.join("loop_b")).unwrap();

        let roots = WorkspaceRoots::for_test(vec![real], vec![]).with_system_aliases_in(&base);

        assert!(roots.aliases.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn test_system_aliases_unreadable_dir_yields_none() {
        let (_guard, base) = fake_root();
        let roots = WorkspaceRoots::for_test(vec![base.join("r")], vec![])
            .with_system_aliases_in(&base.join("missing"));
        assert!(roots.aliases.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn test_system_aliases_dotdot_and_sibling_rejected_without_stat() {
        let roots = WorkspaceRoots::for_test(
            vec![PathBuf::from("/private/tmp/proj")],
            vec![PathBuf::from("/tmp/proj")],
        );
        assert!(roots.admits_lexically(&PathBuf::from("/tmp/proj/a.rs")));
        assert!(!roots.admits_lexically(&lexically_normalize(Path::new("/tmp/proj/../other/a"))));
        assert!(!roots.admits_lexically(Path::new("/tmp/projx/a.rs")));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_system_aliases_real_tmp_on_macos() {
        let dir = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        let canonical = dunce::canonicalize(dir.path()).unwrap();
        assert!(canonical.starts_with("/private/tmp"));

        let roots = WorkspaceRoots::for_test(vec![canonical], vec![]).with_system_aliases();

        assert!(roots.admits_lexically(&dir.path().join("a.rs")));
        assert!(!roots.admits_lexically(Path::new("/tmp/other-dir/a.rs")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_admits_edit_uri_refuses_a_path_under_an_unreadable_ancestor() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, base) = canonical_tempdir();
        let probe = base.join("probe");
        std::fs::create_dir(&probe).unwrap();
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o000)).unwrap();
        let root_bypasses_modes = std::fs::read_dir(&probe).is_ok();
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();
        if root_bypasses_modes {
            return;
        }
        let sealed = base.join("sealed");
        std::fs::create_dir(&sealed).unwrap();
        let roots = WorkspaceRoots::from_paths(std::slice::from_ref(&base)).unwrap();
        let uri = Uri::from(format!("file://{}", sealed.join("new.rs").display()).as_str());
        assert_eq!(roots.edit_uri_verdict(&uri).await, EditUriVerdict::Admitted);

        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o000)).unwrap();
        let verdict = roots.edit_uri_verdict(&uri).await;
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(
            verdict,
            EditUriVerdict::OutOfWorkspace,
            "an unreadable ancestor must not be skipped over"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_admits_edit_uri_refuses_a_dangling_symlink() {
        let (_dir, base) = canonical_tempdir();
        let outside = tempfile::tempdir().unwrap();
        let target = dunce::canonicalize(outside.path()).unwrap().join("x");
        std::os::unix::fs::symlink(&target, base.join("evil.rs")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("nodir"), base.join("evil_dir")).unwrap();
        let roots = WorkspaceRoots::from_paths(std::slice::from_ref(&base)).unwrap();

        for name in ["evil.rs", "evil_dir/file.rs"] {
            let uri = Uri::from(format!("file://{}", base.join(name).display()).as_str());
            assert_eq!(
                roots.edit_uri_verdict(&uri).await,
                EditUriVerdict::OutOfWorkspace,
                "{name}"
            );
        }
        assert!(!target.exists());
    }

    fn share_roots() -> WorkspaceRoots {
        WorkspaceRoots::for_test(vec![PathBuf::from(r"\\?\UNC\Server\Share\ws")], vec![])
    }

    fn share_path(roots: &WorkspaceRoots, url: &str) -> Option<PathBuf> {
        roots.share_path_of(url)
    }

    #[test]
    fn test_share_path_of_accepts_files_under_a_share_root() {
        let roots = share_roots();
        assert_eq!(
            share_path(&roots, "file://SERVER/share/ws/src/a%20b.rs"),
            Some(PathBuf::from(r"\\server\share\ws\src\a b.rs"))
        );
        assert_eq!(
            share_path(&roots, "file://server/Share/ws%5Ca.rs"),
            Some(PathBuf::from(r"\\server\Share\ws\a.rs"))
        );
        let plain = WorkspaceRoots::for_test(vec![PathBuf::from(r"\\server\share")], vec![]);
        assert!(share_path(&plain, "file://server/share/a.rs").is_some());
    }

    #[test]
    fn test_share_path_of_rejects_other_hosts_trees_and_escapes() {
        let roots = share_roots();
        for url in [
            "file://evil/share/ws/a.rs",
            "file:///share/ws/a.rs",
            "https://server/share/ws/a.rs",
            "file://server/share/other/a.rs",
            "file://server/share/wsx/a.rs",
            "file://server/share",
            "file://server/share/ws%5C..%5C..%5Csecret",
            "file://server/share/ws/..%20/a.rs",
            "file://server/share/ws/.%20.%20/a.rs",
            "file://server/share/ws/a.rs:stream",
            "file://server/share/ws/C%3A/a.rs",
            "file://server/%5C%5C%3F%5CC%3A/a.rs",
            "file://server/share/ws/%5C%5C.%5Cpipe",
            "file://server/share/ws/a%00.rs",
            "file://server/share/ws/%FF.rs",
        ] {
            assert_eq!(share_path(&roots, url), None, "{url}");
        }
        let local = WorkspaceRoots::for_test(vec![abs("/ws")], vec![]);
        assert_eq!(share_path(&local, "file://server/share/ws/a.rs"), None);
    }

    #[test]
    fn test_share_components_reads_the_localhost_authority_from_the_text() {
        assert_eq!(
            share_components("file://localhost/share/ws/a%20b.rs"),
            Some((
                "localhost".to_owned(),
                vec!["share".into(), "ws".into(), "a b.rs".into()]
            ))
        );
        assert_eq!(
            share_components("FILE://LocalHost/share/ws/a.rs"),
            Some((
                "localhost".to_owned(),
                vec!["share".into(), "ws".into(), "a.rs".into()]
            ))
        );
        assert_eq!(
            share_components("file://localhostx/share/a.rs").map(|(host, _)| host),
            Some("localhostx".to_owned())
        );
        for uri in [
            "file://localhost/",
            "file://localhost/share/ws/..%20/a.rs",
            "file://localhost/C:/a.rs",
            "file:///share/ws/a.rs",
        ] {
            assert_eq!(share_components(uri), None, "{uri}");
        }
    }

    #[test]
    fn test_share_path_of_accepts_localhost_only_for_a_localhost_root() {
        let on_localhost =
            WorkspaceRoots::for_test(vec![PathBuf::from(r"\\?\UNC\localhost\Share\ws")], vec![]);
        assert_eq!(
            share_path(&on_localhost, "file://localhost/share/ws/a.rs"),
            Some(PathBuf::from(r"\\localhost\share\ws\a.rs"))
        );
        assert_eq!(
            share_path(&share_roots(), "file://localhost/share/ws/a.rs"),
            None
        );
    }

    #[test]
    fn test_publication_path_admits_only_the_workspace_share() {
        let roots = share_roots();
        let ours = Uri::from("file://server/share/ws/a.rs");
        let foreign = Uri::from("file://evil/share/ws/a.rs");
        assert!(roots.admits_publication(&ours));
        assert!(roots.publication_path(&ours).is_some());
        assert!(!roots.admits_publication(&foreign));
        assert_eq!(roots.publication_path(&foreign), None);
        assert!(!roots.admits_uri(&ours), "edits and annotations stay local");
    }
}
