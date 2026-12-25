//! LSP notification storage and management.
//!
//! Stores diagnostics, log messages, and server messages received from LSP servers.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::SystemTime;

use jiff::Timestamp;
use lsp_types::{Diagnostic as LspDiagnostic, Uri};
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::bridge::indexing::{IndexingPolicy, IndexingReset, IndexingState, IndexingTracker};
use crate::bridge::resources::{CanonicalForm, DiagnosticsResourceUri, PublishedDiagnosticsUri};
use crate::bridge::{
    DiagnosticsAvailability, DocumentTracker, DocumentVersion, Opening, uri_to_path,
};
use crate::config::{BoundedText, ServerId};
use crate::lsp::tsserver_pin::warn_if_pin_ignored;
use crate::util::{WarnLimiter, truncate_string};

mod bounds;
mod pulled_index;

pub use bounds::BoundedDiagnostics;
use bounds::{MAX_ENTRY_TEXT_BYTES, cap_diagnostics_entry_size};
use pulled_index::{PulledIndex, point};
pub use pulled_index::{ReportedSeverity, reported_code};

/// Maximum number of log entries stored per server.
const MAX_LOG_ENTRIES: usize = 100;

/// Global budget for distinct-URI diagnostic entries, shared work-conservingly
/// across every registered diagnostics-route server rather than claimed by
/// one server alone.
///
/// Guards against unbounded growth when a spawned LSP server publishes
/// diagnostics for an unbounded number of distinct URIs over a long-running
/// session, matching the bounding already applied to `logs`/`messages`.
/// Eviction only triggers once this global total is reached; it then targets
/// whichever server most exceeds its fair share of
/// `MAX_DIAGNOSTIC_ENTRIES / diagnostics_route_count` (see
/// [`NotificationCache::set_diagnostics_route_count`]). If no server exceeds
/// its share, eviction falls back to the writer's own oldest entry instead
/// -- even if the writer is itself within its share -- since it is the one
/// whose new entry needs room; a narrower fallback further evicts from the
/// largest other in-share server only if the writer itself has no entries
/// yet (its very first write) and every existing server is already within
/// its own share, since otherwise there would be nothing to evict and the
/// aggregate cap could be exceeded (see the private `server_to_evict_from`
/// for both fallbacks). A quieter, non-writer server that is within its fair
/// share is otherwise never touched (#266). A single active server can
/// still use the full budget when other registered servers are idle (#276)
/// instead of being capped at a static equal split regardless of how much
/// of it they actually use. Which single entry within the chosen server (or
/// another over-share one) is actually removed is further refined by
/// emptiness -- see the private `entry_to_evict` (#284).
pub const MAX_DIAGNOSTIC_ENTRIES: usize = 1000;

/// A `file:` URI normalized for cache lookup; only built by [`Self::of`], so a
/// raw URI string can never be mistaken for a key.
///
/// On Windows, URI comparisons must be case-insensitive: the filesystem is
/// case-insensitive and different tools (e.g. rust-analyzer vs std) may
/// produce drive letters in different cases (`C:` vs `c:`).
/// Lowercasing the entire URI is safe for `file://` URIs because they have
/// no case-sensitive query or fragment components.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DiagnosticsKey(String);

impl DiagnosticsKey {
    pub(crate) fn of(uri: &Uri) -> Self {
        let text: &str = uri.as_ref();
        if cfg!(windows) {
            Self(text.to_ascii_lowercase())
        } else {
            Self(text.to_owned())
        }
    }
}

/// How a cached entry's URI relates to the canonical path of its file.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Spelling {
    /// The server published under the canonical spelling of the path.
    Canonical,
    /// The server published under a symlink alias of the file at this key.
    Alias(DiagnosticsKey),
}

/// Where a cached diagnostics list came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Provenance {
    /// Delivered by `textDocument/publishDiagnostics`.
    Pushed,
    /// Answered to a `textDocument/diagnostic` request.
    Pulled,
}

/// Identifies one cache slot: a published URI and the way its diagnostics arrived.
///
/// A file has at most one `Pulled` slot, always under its canonical URI, next
/// to its `Pushed` slots, so neither source erases the other.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct SlotKey {
    uri: DiagnosticsKey,
    provenance: Provenance,
}

impl SlotKey {
    const fn pushed(uri: DiagnosticsKey) -> Self {
        Self {
            uri,
            provenance: Provenance::Pushed,
        }
    }

    const fn pulled(uri: DiagnosticsKey) -> Self {
        Self {
            uri,
            provenance: Provenance::Pulled,
        }
    }
}

/// Orders the pulls of one server: a later request gets a greater ticket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct PullTicket(u64);

/// Counts how often a server's diagnostics were cleared, so a pull answered by
/// a process that has since been replaced can be recognized.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ClearEpoch(u64);

/// A pull request's claim on the cache, issued by [`NotificationCache::begin_pull`]
/// before the request is sent and redeemed by
/// [`NotificationCache::store_pulled_diagnostics_with`].
#[derive(Debug, Clone, Copy)]
pub struct PullStamp {
    ticket: PullTicket,
    epoch: ClearEpoch,
    version: DocumentVersion,
}

impl PullStamp {
    /// Document version the pull was requested at.
    pub(crate) const fn version(self) -> DocumentVersion {
        self.version
    }
}

/// The state of a tracked document a pulled report answers: which opening of
/// the file it was and which version `didOpen`/`didChange` last told the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentStamp {
    opening: Option<Opening>,
    version: DocumentVersion,
}

impl DocumentStamp {
    /// The document state of `opening` at `version`.
    pub const fn new(opening: Option<Opening>, version: DocumentVersion) -> Self {
        Self { opening, version }
    }

    /// The opening of the file this state belongs to, when known.
    pub(crate) const fn opening(self) -> Option<Opening> {
        self.opening
    }

    /// The document version of this state.
    pub(crate) const fn version(self) -> DocumentVersion {
        self.version
    }
}

/// Whether the tracker still holds the document version a pull was requested at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionCheck {
    /// The tracked version still equals the stamped one.
    Current,
    /// The document was resynced to another version while the pull was in flight.
    Moved,
}

/// Why a pull report was not stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Discard {
    /// A pull issued later already stored its report.
    OlderTicket,
    /// The server's diagnostics were cleared after the pull was issued.
    ServerCleared,
    /// The document moved to another version while the pull was in flight.
    VersionMoved,
    /// No entry could be evicted to make room.
    NoRoom,
}

/// What a stored pull report did to the file's pulled slot.
#[derive(Debug)]
pub enum SlotChange {
    /// The slot already held exactly this list.
    Identical,
    /// The slot was replaced; `before` is the file's snapshot taken just
    /// before, so the merged views can be compared. `None` when the caller
    /// did not ask for one (nobody is subscribed): the view is then taken to
    /// have changed.
    Replaced { before: Option<DiagnosticSources> },
}

/// Whether a pull write takes the snapshot a view comparison needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotBefore {
    /// Take it.
    Take,
    /// Skip it; nobody compares views.
    Skip,
}

/// A capacity eviction found nothing it may remove.
#[derive(Debug)]
struct NoRoom {
    /// Files whose slots were evicted before the search ran dry.
    evicted: Vec<DiagnosticsKey>,
}

/// Result of [`NotificationCache::store_pulled_diagnostics_with`].
#[derive(Debug)]
#[must_use]
pub enum PullWrite {
    /// The report is now the file's pulled slot.
    Stored {
        slot: SlotChange,
        /// Files whose slots were evicted to make room.
        evicted: Vec<DiagnosticsKey>,
    },
    /// The report was dropped and is handed back.
    Discarded {
        reason: Discard,
        /// Files whose slots were evicted before the pull was dropped.
        evicted: Vec<DiagnosticsKey>,
        items: BoundedDiagnostics,
    },
}

/// Result of [`NotificationCache::write_published_diagnostics`].
#[derive(Debug)]
#[must_use]
pub enum PushWrite {
    /// The publish is now cached.
    Stored {
        /// Files whose slots were evicted to make room for the published one.
        evicted: Vec<DiagnosticsKey>,
    },
    /// The publish was refused and nothing about the file changed: its URI
    /// spellings are at their cap, or no entry could be evicted to make room.
    Dropped {
        /// Files whose slots were evicted before the publish was refused.
        evicted: Vec<DiagnosticsKey>,
    },
}

impl PushWrite {
    /// Files whose slots were evicted by the write.
    #[must_use]
    pub fn evicted(&self) -> &[DiagnosticsKey] {
        match self {
            Self::Stored { evicted } | Self::Dropped { evicted } => evicted,
        }
    }
}

/// Whether the merged diagnostics of a file differ before and after a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeOutcome {
    /// A read would now return something else.
    Changed,
    /// A read would return the same diagnostics.
    Unchanged,
}

impl ChangeOutcome {
    /// Compares two merged views as multisets of serialized diagnostics; an
    /// absent view differs from a present but empty one.
    pub(crate) fn of(before: Option<&DiagnosticInfo>, after: Option<&DiagnosticInfo>) -> Self {
        Self::compare(before, after, |d| serde_json::to_vec(d).ok())
    }

    /// [`Self::of`] over a caller-chosen serializer. A diagnostic that cannot
    /// be serialized makes its view incomparable, which reads as a change:
    /// the conservative side is to notify.
    fn compare(
        before: Option<&DiagnosticInfo>,
        after: Option<&DiagnosticInfo>,
        serialize: impl Fn(&LspDiagnostic) -> Option<Vec<u8>>,
    ) -> Self {
        let fingerprint = |info: &DiagnosticInfo| -> Option<Vec<Vec<u8>>> {
            let mut items = info
                .diagnostics
                .iter()
                .map(&serialize)
                .collect::<Option<Vec<_>>>()?;
            items.sort_unstable();
            Some(items)
        };
        match (before, after) {
            (None, None) => Self::Unchanged,
            (Some(before), Some(after)) => match (fingerprint(before), fingerprint(after)) {
                (Some(before), Some(after)) if before == after => Self::Unchanged,
                _ => Self::Changed,
            },
            _ => Self::Changed,
        }
    }
}

/// What the document tracker says about the document a push is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentSync {
    /// The server was last told this opening and version of the document.
    Synced(DocumentStamp),
    /// The document is not open for the server.
    NotOpen,
    /// No tracker is attached, so there is nothing to compare with.
    Unattached,
}

/// Whether a push supersedes the pulled slot of its file.
///
/// A push carrying a newer document version than the pull answered does. Any
/// push does when the tracked document is no longer at the pulled version
/// (it moved on, or a closed or evicted document restarted its version) or is
/// not open. While the document still is at the pulled version the pull
/// stays, whether the push carries an equal, a lower or no version: servers
/// that push and pull one version keep both slots, and a versionless flycheck
/// push must not erase the pulled native diagnostics (bridge/004). A document
/// closed and reopened since the pull is handled by [`NotificationCache`]
/// itself, since its version can coincide with the pulled one again.
///
/// Without a tracker ([`DocumentSync::Unattached`]) only a newer version counts.
fn pull_is_superseded(
    pulled: DocumentStamp,
    pushed: Option<DocumentVersion>,
    sync: DocumentSync,
) -> bool {
    match (pushed, sync) {
        (Some(pushed), _) if pushed > pulled.version() => true,
        (_, DocumentSync::Unattached) => false,
        (_, DocumentSync::NotOpen) => true,
        (_, DocumentSync::Synced(current)) => current != pulled,
    }
}

/// Which file's slots a capacity eviction must leave alone.
#[derive(Debug, Clone, Copy)]
enum Protect<'a> {
    Nothing,
    File(&'a DiagnosticsKey),
}

/// Indices into a pushed entry's diagnostics that a pull of the same document
/// state (same opening, same version) reported as well.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Covered(BTreeSet<usize>);

/// Most `source` values learned per server from its pull reports.
const MAX_LEARNED_PULL_SOURCES: usize = 32;

/// Longest `source` value that is learned.
const MAX_DIAGNOSTIC_SOURCE_BYTES: usize = 128;

/// The `source` of a diagnostic (`"Pylance"`, `"rustc"`), bounded so a server
/// cannot make the cache remember an arbitrary amount of text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DiagnosticSource(BoundedText<MAX_DIAGNOSTIC_SOURCE_BYTES>);

impl DiagnosticSource {
    fn of(diagnostic: &LspDiagnostic) -> Option<Self> {
        let text = diagnostic.source.as_deref()?;
        BoundedText::new(text).ok().map(Self)
    }
}

/// Whether a pushed entry still describes the document state the tracker last
/// synced to the server, and what of it a pull has since answered for.
///
/// Computed under the cache lock from the entry, the tracker and the file's
/// pulled slot, so a read and the notification decision behind it agree.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Freshness {
    /// Nothing is excluded: the entry is current, unversioned, the document is
    /// not tracked, or no pull at the synced state answers for the file.
    Current,
    /// The entry is older (or from another opening) than the synced state and
    /// the same server's pull at that state exists: the covered items are
    /// what that pull did not repeat, so they are dropped from the merge.
    Superseded { covered: Covered },
}

impl Freshness {
    fn excludes(&self, index: usize) -> bool {
        match self {
            Self::Current => false,
            Self::Superseded { covered } => covered.0.contains(&index),
        }
    }
}

/// How a cached entry's diagnostics arrived, with the bookkeeping that only
/// exists for that way.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Origin {
    /// Delivered by `textDocument/publishDiagnostics`.
    Pushed {
        spelling: Spelling,
        /// Document version the server published the diagnostics for, if any.
        version: Option<DocumentVersion>,
        /// The tracked opening of the document when the publish arrived, or
        /// `None` without a tracker or an open document.
        opening: Option<Opening>,
        /// The diagnostics a pull of the same document state reported too;
        /// reset by a new publish, grown when the pulled slot is retired.
        covered: Covered,
    },
    /// Answered to a `textDocument/diagnostic` request, always for a known
    /// document version and under the file's canonical URI.
    Pulled {
        /// Orders the pulls of the file's pulled slot.
        ticket: PullTicket,
        /// The document state the pull answers: the tracked opening when the
        /// report was stored (`None` without a tracker or an open document)
        /// and the version the pull was requested at.
        state: DocumentStamp,
    },
}

impl Origin {
    /// Document version the entry's diagnostics were produced for.
    const fn version(&self) -> Option<DocumentVersion> {
        match self {
            Self::Pushed { version, .. } => *version,
            Self::Pulled { state, .. } => Some(state.version()),
        }
    }

    const fn provenance(&self) -> Provenance {
        match self {
            Self::Pushed { .. } => Provenance::Pushed,
            Self::Pulled { .. } => Provenance::Pulled,
        }
    }
}

/// One cached diagnostics entry with all of its bookkeeping, so the indices
/// derived from it are only ever touched by `insert_entry`/`take_entry`.
#[derive(Debug)]
struct CachedEntry {
    /// URI the entry is stored under.
    uri: Uri,
    diagnostics: Vec<LspDiagnostic>,
    /// Server that published the entry.
    owner: ServerId,
    /// Position in `owner`'s write order.
    seq: u64,
    /// When the server's answer was stored, to tell whether the file was
    /// written since.
    received: SystemTime,
    origin: Origin,
}

impl CachedEntry {
    /// The entry as a [`DiagnosticInfo`], with the version taken from its origin.
    fn info(&self) -> DiagnosticInfo {
        DiagnosticInfo {
            uri: self.uri.clone(),
            version: self.origin.version(),
            diagnostics: self.diagnostics.clone(),
        }
    }

    /// Key of the file this entry belongs to, given the entry's own `key`.
    const fn file<'a>(&'a self, key: &'a SlotKey) -> &'a DiagnosticsKey {
        match &self.origin {
            Origin::Pushed {
                spelling: Spelling::Alias(canonical),
                ..
            } => canonical,
            Origin::Pushed {
                spelling: Spelling::Canonical,
                ..
            }
            | Origin::Pulled { .. } => &key.uri,
        }
    }
}

/// The cache key under which diagnostics for the file behind `uri` are
/// stored, for matching [`NotificationCache::clear_server_diagnostics`]
/// results against a subscription.
pub fn diagnostics_cache_key(uri: &DiagnosticsResourceUri) -> Option<DiagnosticsKey> {
    let path = crate::bridge::resources::parse_uri(uri.as_str()).ok()?;
    let lsp_uri = crate::bridge::try_path_to_uri(path.as_path())?;
    Some(DiagnosticsKey::of(&lsp_uri))
}

/// Maximum number of distinct published URIs (a canonical path and its
/// symlink aliases) whose diagnostics are unioned under one file; bounds how
/// far a misbehaving server can fan a single file out.
const MAX_SOURCES_PER_FILE: usize = 8;

/// Maximum number of server messages stored per server.
const MAX_SERVER_MESSAGES: usize = 50;

/// Most empty-entry removals remembered for replay on `subscriptions/listen`:
/// as many as the cache can hold entries, so a full cache cleared at once
/// (e.g. a server restart) loses no replayable clear.
const MAX_RECENT_EVICTIONS: usize = MAX_DIAGNOSTIC_ENTRIES;

/// Most evicted files remembered per server for `NotificationCache::availability`.
const MAX_EVICTION_MARKS: usize = MAX_DIAGNOSTIC_ENTRIES;

/// How long an empty-entry removal stays replayable.
const EVICTION_REPLAY_WINDOW: std::time::Duration = std::time::Duration::from_mins(2);

/// File keys of empty entries removed within `EVICTION_REPLAY_WINDOW`.
///
/// `at` is the source of truth; `order` is an expiry queue over it in which an
/// item whose instant differs from `at`'s is stale (the key was re-recorded or
/// dropped) and is skipped. Re-recording a key adds an order item, so `order`
/// is rebuilt from `at` once it exceeds twice `at`'s size, keeping both
/// bounded under churn on few keys. Over `MAX_RECENT_EVICTIONS` the oldest
/// record is forgotten and logged once per window.
#[derive(Debug, Default)]
struct EvictionRecord {
    at: HashMap<DiagnosticsKey, std::time::Instant>,
    order: VecDeque<(DiagnosticsKey, std::time::Instant)>,
    overflow_warn: WarnLimiter,
}

impl EvictionRecord {
    fn record(&mut self, file: DiagnosticsKey, now: std::time::Instant) {
        self.prune_expired(now);
        self.at.insert(file.clone(), now);
        self.order.push_back((file, now));
        while self.at.len() > MAX_RECENT_EVICTIONS {
            self.forget_oldest(now);
        }
        if self.order.len() > self.at.len().saturating_mul(2) {
            self.compact();
        }
    }

    fn contains(&self, key: &DiagnosticsKey, now: std::time::Instant) -> bool {
        self.at
            .get(key)
            .is_some_and(|at| now.saturating_duration_since(*at) <= EVICTION_REPLAY_WINDOW)
    }

    fn is_live(&self, key: &DiagnosticsKey, at: std::time::Instant) -> bool {
        self.at.get(key) == Some(&at)
    }

    fn prune_expired(&mut self, now: std::time::Instant) {
        while let Some((key, at)) = self
            .order
            .pop_front_if(|(_, at)| now.saturating_duration_since(*at) > EVICTION_REPLAY_WINDOW)
        {
            if self.is_live(&key, at) {
                self.at.remove(&key);
            }
        }
    }

    fn forget_oldest(&mut self, now: std::time::Instant) {
        while let Some((key, at)) = self.order.pop_front() {
            if self.is_live(&key, at) {
                self.at.remove(&key);
                self.warn_overflow(now);
                return;
            }
        }
    }

    fn warn_overflow(&mut self, now: std::time::Instant) {
        if self.overflow_warn.due(now, EVICTION_REPLAY_WINDOW) {
            warn!(
                max = MAX_RECENT_EVICTIONS,
                window_secs = EVICTION_REPLAY_WINDOW.as_secs(),
                "too many diagnostics clears evicted within the replay window, \
                 forgetting the oldest; a re-attaching listen may miss them"
            );
        }
    }

    fn compact(&mut self) {
        let mut live: Vec<_> = self.at.iter().map(|(k, at)| (k.clone(), *at)).collect();
        live.sort_by_key(|(_, at)| *at);
        self.order = live.into();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.at.len()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.at.is_empty()
    }
}

/// What was cached for a file when capacity eviction removed its last entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvictedContent {
    /// Only empty lists: the file was clean.
    Clean,
    /// A non-empty list: what the server said is no longer known.
    Lost,
}

#[derive(Debug)]
struct EvictionMark {
    owner: ServerId,
    content: EvictedContent,
    seq: u64,
}

/// Files whose entries capacity eviction removed, so a read can tell a clean
/// file or lost diagnostics from a file nothing was ever published for.
///
/// Bounded to `MAX_EVICTION_MARKS` per server, so one server cannot displace
/// another's marks. A file's mark belongs to the server that recorded it last.
/// Once a server forgets its own oldest mark the server is `overflowed`, and a
/// file without entry or mark is then reported as possibly evicted rather than
/// as pending. A server's marks and overflow are dropped with its diagnostics
/// (respawn), and a file's mark with its next entry. The overflow also ends
/// with the server's next accepted write, so a file forgotten before it reads
/// as pending again instead of possibly evicted for as long as the process
/// runs.
#[derive(Debug, Default)]
struct EvictionMarks {
    by_file: HashMap<DiagnosticsKey, EvictionMark>,
    order: HashMap<ServerId, BTreeMap<u64, DiagnosticsKey>>,
    next_seq: u64,
    overflowed: HashSet<ServerId>,
}

impl EvictionMarks {
    /// Marks `file`; returns whether that changed what a read of it says (it
    /// had no mark, or one with other content).
    fn record(&mut self, file: DiagnosticsKey, owner: ServerId, content: EvictedContent) -> bool {
        let previous = self.by_file.get(&file).map(|previous| previous.content);
        let content = match previous {
            Some(EvictedContent::Lost) => EvictedContent::Lost,
            _ => content,
        };
        let changed = previous != Some(content);
        self.forget_file(&file);
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        let ordered = self.order.entry(owner.clone()).or_default();
        ordered.insert(seq, file.clone());
        let mut overflow = false;
        while ordered.len() > MAX_EVICTION_MARKS {
            let Some((_, oldest)) = ordered.pop_first() else {
                break;
            };
            self.by_file.remove(&oldest);
            overflow = true;
        }
        if overflow {
            self.overflowed.insert(owner.clone());
        }
        self.by_file.insert(
            file,
            EvictionMark {
                owner,
                content,
                seq,
            },
        );
        changed
    }

    fn forget_file(&mut self, file: &DiagnosticsKey) {
        if let Some(mark) = self.by_file.remove(file) {
            self.unorder(&mark.owner, mark.seq);
        }
    }

    fn unorder(&mut self, owner: &ServerId, seq: u64) {
        if let Some(owned) = self.order.get_mut(owner) {
            owned.remove(&seq);
            if owned.is_empty() {
                self.order.remove(owner);
            }
        }
    }

    fn forget_server(&mut self, server: &ServerId) {
        self.by_file.retain(|_, mark| &mark.owner != server);
        self.order.remove(server);
        self.overflowed.remove(server);
    }

    /// Turns `owner`'s clean marks into lost ones and returns their files.
    fn lose_clean_marks(&mut self, owner: &ServerId) -> Vec<DiagnosticsKey> {
        self.by_file
            .iter_mut()
            .filter(|(_, mark)| mark.owner == *owner && mark.content == EvictedContent::Clean)
            .map(|(file, mark)| {
                mark.content = EvictedContent::Lost;
                file.clone()
            })
            .collect()
    }

    fn content(&self, file: &DiagnosticsKey) -> Option<EvictedContent> {
        self.by_file.get(file).map(|mark| mark.content)
    }

    fn has_overflowed(&self, server: &ServerId) -> bool {
        self.overflowed.contains(server)
    }

    fn any_lost(&self) -> bool {
        !self.overflowed.is_empty()
            || self
                .by_file
                .values()
                .any(|mark| mark.content == EvictedContent::Lost)
    }

    /// Ends `server`'s overflow and returns whether it was set. Called before
    /// the write's own evictions, which can start a new one.
    fn clear_overflow(&mut self, server: &ServerId) -> bool {
        self.overflowed.remove(server)
    }

    fn restore_overflow(&mut self, server: &ServerId) {
        self.overflowed.insert(server.clone());
    }
}

/// Borrows a diagnostic's free-form `message` as plain text, regardless of
/// whether the server sent it as a plain string or (per LSP 3.18)
/// `MarkupContent`.
pub fn message_as_str(message: &lsp_types::Message) -> &str {
    match message {
        lsp_types::Message::String(s) => s,
        lsp_types::Message::MarkupContent(m) => &m.value,
    }
}

/// Information about diagnostics for a document.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticInfo {
    /// URI of the document.
    pub uri: Uri,
    /// Document version when diagnostics were received.
    pub version: Option<DocumentVersion>,
    /// List of diagnostics.
    pub diagnostics: Vec<LspDiagnostic>,
}

/// How an entry of a [`DiagnosticSources`] snapshot arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SourceOrigin {
    /// Published under this spelling of the path.
    Pushed(Spelling),
    /// Answered to a pull, under the canonical spelling.
    Pulled,
}

impl SourceOrigin {
    const fn is_pulled(&self) -> bool {
        matches!(self, Self::Pulled)
    }
}

impl From<&Origin> for SourceOrigin {
    fn from(origin: &Origin) -> Self {
        match origin {
            Origin::Pushed { spelling, .. } => Self::Pushed(spelling.clone()),
            Origin::Pulled { .. } => Self::Pulled,
        }
    }
}

/// One cached entry of a [`DiagnosticSources`] snapshot.
#[derive(Debug, Clone)]
struct SourceEntry {
    info: DiagnosticInfo,
    origin: SourceOrigin,
    freshness: Freshness,
}

/// Owned snapshot of the diagnostics cached for one file, possibly spread
/// over several published URIs (a canonical path plus symlink aliases) and
/// over a pushed and a pulled source.
///
/// Taken under the cache lock by [`NotificationCache::diagnostic_sources`];
/// the clone/dedupe/sort/cap work in [`Self::merge`] then runs after the
/// guard is dropped, so the diagnostics pump is never blocked behind it.
#[derive(Debug, Clone)]
pub struct DiagnosticSources {
    requested: Uri,
    entries: Vec<SourceEntry>,
}

impl DiagnosticSources {
    /// Replaces the snapshot's pulled entry with `diagnostics`, for a pull
    /// report that was answered but not stored.
    pub(crate) fn with_pulled(
        mut self,
        file: &Uri,
        version: Option<DocumentVersion>,
        diagnostics: BoundedDiagnostics,
    ) -> Self {
        self.entries.retain(|entry| !entry.origin.is_pulled());
        self.entries.push(SourceEntry {
            info: DiagnosticInfo {
                uri: file.clone(),
                version,
                diagnostics: diagnostics.into_vec(),
            },
            origin: SourceOrigin::Pulled,
            freshness: Freshness::Current,
        });
        self
    }

    /// Collapses the sources into one entry for the requested file.
    ///
    /// - No source: `None`.
    /// - One pushed source: returned unchanged, with its own `uri` and
    ///   `version`, even when it is a symlink alias.
    /// - Otherwise: pulled diagnostics come first and are never collapsed
    ///   among themselves; a pushed diagnostic is dropped when it duplicates a
    ///   pulled one (same problem, see `PulledIndex::contains_same_problem`) or an earlier
    ///   pushed one (equal in every field). The result is ordered by range
    ///   (stable) and re-capped to the per-entry size bound. The entry's `uri`
    ///   is the requested one and its `version` is that of the pushed source
    ///   published under the canonical spelling, else the pulled one's, else
    ///   `None`.
    ///
    /// # Examples
    ///
    /// ```
    /// use lsp_types::Uri;
    /// use mcpls_core::bridge::NotificationCache;
    ///
    /// let cache = NotificationCache::new();
    /// let uri = Uri::from("file:///workspace/main.rs".to_owned());
    /// let sources = cache.diagnostic_sources(&uri);
    /// assert!(sources.merge().is_none());
    /// ```
    #[must_use]
    pub fn merge(self) -> Option<DiagnosticInfo> {
        let Self { requested, entries } = self;
        let has_pulled = entries.iter().any(|entry| entry.origin.is_pulled());
        if entries.len() <= 1 && !has_pulled {
            return entries.into_iter().next().map(|entry| entry.info);
        }
        let version = entries
            .iter()
            .find(|entry| {
                entry.origin == SourceOrigin::Pushed(Spelling::Canonical)
                    && entry.freshness == Freshness::Current
            })
            .and_then(|entry| entry.info.version)
            .or_else(|| {
                entries
                    .iter()
                    .find(|entry| entry.origin.is_pulled())
                    .and_then(|entry| entry.info.version)
            });

        let (pulled, pushed): (Vec<SourceEntry>, Vec<SourceEntry>) = entries
            .into_iter()
            .partition(|entry| entry.origin.is_pulled());
        let pulled: Vec<LspDiagnostic> = pulled
            .into_iter()
            .flat_map(|entry| entry.info.diagnostics)
            .collect();
        let index = PulledIndex::new(&pulled);
        let mut seen: HashSet<Vec<u8>> = HashSet::new();
        let mut kept_pushed = Vec::new();
        let pushed_items = pushed.into_iter().flat_map(|entry| {
            let SourceEntry {
                info, freshness, ..
            } = entry;
            info.diagnostics
                .into_iter()
                .enumerate()
                .filter(move |(position, _)| !freshness.excludes(*position))
                .map(|(_, diagnostic)| diagnostic)
        });
        for diagnostic in pushed_items {
            if index.contains_same_problem(&diagnostic) {
                continue;
            }
            // A serialization error cannot happen for a `Diagnostic`; keeping
            // the item is the safe fallback.
            if serde_json::to_vec(&diagnostic).map_or(true, |bytes| seen.insert(bytes)) {
                kept_pushed.push(diagnostic);
            }
        }
        drop(index);
        let mut merged = pulled;
        merged.extend(kept_pushed);
        merged.sort_by_key(|d| (point(d.range.start), point(d.range.end)));
        cap_diagnostics_entry_size(&requested, &mut merged);

        Some(DiagnosticInfo {
            uri: requested,
            version,
            diagnostics: merged,
        })
    }
}

/// Wire schema of a [`Timestamp`] field: an RFC 3339 string.
fn date_time_schema(_: &mut SchemaGenerator) -> Schema {
    schemars::json_schema!({ "type": "string", "format": "date-time" })
}

/// A log entry from the LSP server.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct LogEntry {
    /// Id of the server that sent the entry.
    pub server: ServerId,
    /// Log level.
    pub level: LogLevel,
    /// Log message.
    pub message: String,
    /// Timestamp when the log was received.
    #[schemars(schema_with = "date_time_schema")]
    pub timestamp: Timestamp,
}

/// Severity of a server log or message, mirroring the LSP `MessageType` levels.
///
/// Ordered from most to least severe: `Error`, `Warning`, `Info`, `Log`, `Debug`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
pub enum LogLevel {
    /// Error level.
    Error,
    /// Warning level.
    Warning,
    /// Info level.
    Info,
    /// LSP `Log` level.
    Log,
    /// Debug level; also used for unrecognized LSP message types.
    Debug,
}

impl LogLevel {
    const fn rank(self) -> u8 {
        match self {
            Self::Error => 0,
            Self::Warning => 1,
            Self::Info => 2,
            Self::Log => 3,
            Self::Debug => 4,
        }
    }

    /// Whether a log of this level is at least as severe as `min`.
    ///
    /// # Examples
    ///
    /// ```
    /// use mcpls_core::bridge::LogLevel;
    ///
    /// assert!(LogLevel::Error.meets(LogLevel::Warning));
    /// assert!(!LogLevel::Log.meets(LogLevel::Info));
    /// assert!(LogLevel::Log.meets(LogLevel::Debug));
    /// assert!(LogLevel::Debug.meets(LogLevel::Debug));
    /// ```
    #[must_use]
    pub const fn meets(self, min: Self) -> bool {
        self.rank() <= min.rank()
    }
}

impl From<lsp_types::MessageType> for LogLevel {
    fn from(msg_type: lsp_types::MessageType) -> Self {
        match msg_type {
            lsp_types::MessageType::Error => Self::Error,
            lsp_types::MessageType::Warning => Self::Warning,
            lsp_types::MessageType::Info => Self::Info,
            lsp_types::MessageType::Log => Self::Log,
            lsp_types::MessageType::Debug | lsp_types::MessageType::Custom(_) => Self::Debug,
        }
    }
}

/// A message from the LSP server.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ServerMessage {
    /// Id of the server that sent the message.
    pub server: ServerId,
    /// Message type.
    pub message_type: LogLevel,
    /// Message content.
    pub message: String,
    /// Timestamp when the message was received.
    #[schemars(schema_with = "date_time_schema")]
    pub timestamp: Timestamp,
}

/// Entries of one kind, at most `CAP` per server so a chatty server evicts only
/// its own, merged back into arrival order on read.
#[derive(Debug)]
struct ServerFeed<T, const CAP: usize> {
    next_seq: u64,
    by_server: HashMap<ServerId, VecDeque<(u64, T)>>,
}

impl<T, const CAP: usize> ServerFeed<T, CAP> {
    fn new() -> Self {
        Self {
            next_seq: 0,
            by_server: HashMap::new(),
        }
    }

    fn push(&mut self, server: ServerId, entry: T) {
        let queue = self.by_server.entry(server).or_default();
        if queue.len() >= CAP {
            queue.pop_front();
        }
        queue.push_back((self.next_seq, entry));
        self.next_seq = self.next_seq.saturating_add(1);
    }

    /// Oldest first; the entries of `server` only when it is given.
    fn entries(&self, server: Option<&ServerId>) -> Vec<&T> {
        let mut entries: Vec<&(u64, T)> = server.map_or_else(
            || self.by_server.values().flatten().collect(),
            |server| self.by_server.get(server).into_iter().flatten().collect(),
        );
        entries.sort_unstable_by_key(|(seq, _)| *seq);
        entries.into_iter().map(|(_, entry)| entry).collect()
    }
}

/// Cache for LSP server notifications.
#[derive(Debug)]
pub struct NotificationCache {
    /// Diagnostics entries by published URI.
    entries: HashMap<SlotKey, CachedEntry>,
    /// Per-server entry keys ordered oldest-write-first, keyed by a
    /// monotonic sequence number rather than position: a re-publish removes
    /// its old entry by key in `O(log n)` instead of scanning for it, which a
    /// plain `VecDeque` would require. Not independently capped per server --
    /// only the aggregate across all servers is bounded, by
    /// `MAX_DIAGNOSTIC_ENTRIES` -- but each server's own map length is what
    /// eviction compares against its fair share (see
    /// [`NotificationCache::server_to_evict_from`]) to decide which server
    /// loses an entry once the aggregate is full, so one server's write
    /// volume can never evict another's entries while it still has room
    /// left in the global budget (#266, #276).
    order: HashMap<ServerId, BTreeMap<u64, SlotKey>>,
    /// Canonical file key -> keys of the entries (the canonical path and its
    /// symlink aliases) whose diagnostics are unioned on read.
    files: HashMap<DiagnosticsKey, BTreeSet<SlotKey>>,
    /// Next sequence number to assign in `order`. Shared across every
    /// server's order map and monotonically increasing for the cache's
    /// lifetime; never reused, so it never collides with an older entry
    /// still pending eviction.
    next_diagnostic_seq: u64,
    /// Next ticket handed to a pull by [`Self::begin_pull`].
    next_pull_ticket: u64,
    /// Per server, the `source` values its non-empty full pull reports carried,
    /// so a pushed item with such a source is known to be one the server
    /// reports through pulls too. Dropped with the server's diagnostics.
    pull_sources: HashMap<ServerId, Vec<DiagnosticSource>>,
    /// Per-server count of [`Self::clear_server_diagnostics`] calls; absent
    /// means epoch zero.
    clear_epochs: HashMap<ServerId, ClearEpoch>,
    /// Number of registered diagnostics-route servers currently sharing the
    /// `MAX_DIAGNOSTIC_ENTRIES` budget, explicitly configured via
    /// [`NotificationCache::set_diagnostics_route_count`].
    ///
    /// `None` until that setter is called -- `per_server_budget` then falls
    /// back to the number of servers whose `order` entry is
    /// non-empty (i.e. currently holds at least one entry) rather than
    /// treating an unset count as `1`, which used to hand a single early
    /// publisher the entire budget with no fair-share partitioning at all
    /// (#283). The explicit setter remains the preferred path when the
    /// caller knows it up front: it pre-accounts for servers that are
    /// registered but have not published anything yet, avoiding a window
    /// where an early publisher is temporarily over-allocated before a
    /// slower server's first write grows `order`.
    diagnostics_route_count: Option<usize>,

    /// Count of entries in `entries` whose diagnostics list is currently
    /// empty (`[]`), i.e. an LSP server reporting a previously-tracked file
    /// as now clean. A plain counter, not a duplicated key set, so `0` is an
    /// `O(1)` signal that lets `entry_to_evict` skip its empty-entry search
    /// entirely in the common steady state of a codebase full of real
    /// diagnostics (#284) -- which entry is empty is still answered by
    /// looking the key up in `entries` itself (see the private
    /// `is_empty_entry`), not by mirroring membership here. Maintained only
    /// by `insert_entry`/`take_entry`.
    empty_diagnostics_count: usize,
    /// Empty entries removed within `EVICTION_REPLAY_WINDOW`. Only empty
    /// entries are recorded: a clear lost to eviction is what a listen
    /// re-attaching after its lease gap must still replay, while replaying a
    /// removed non-empty entry would make clients re-read "not published" and
    /// drop valid errors, so a non-empty entry evicted by capacity is never
    /// replayed. Written only by `evict_entry`, never by publishers.
    recent_evictions: EvictionRecord,
    /// Files whose last entry capacity eviction removed; see
    /// [`Self::availability`]. Unlike `recent_evictions` it is written by
    /// capacity evictions only, never by a server clear.
    eviction_marks: EvictionMarks,
    /// Tracker whose synced versions tell whether a push supersedes a pulled
    /// slot; see [`Self::attach_documents`].
    documents: Option<Arc<DocumentTracker>>,
    /// Recent log entries, bounded per server.
    logs: ServerFeed<LogEntry, MAX_LOG_ENTRIES>,
    /// Recent server messages, bounded per server.
    messages: ServerFeed<ServerMessage, MAX_SERVER_MESSAGES>,
    /// Server ids whose `textDocument/publishDiagnostics` push notifications
    /// are known to be dark: `Translator::respawn_if_dead` replaced a crashed
    /// process for this id, and the replacement's notification receiver is
    /// drained and discarded rather than wired into a running
    /// `diagnostics_pump` (#249's documented trade-off -- the pump's
    /// remaining dependencies live in `serve_with`'s scope, not
    /// `Translator`'s). Once marked, an id is never unmarked here: only a
    /// full mcpls process restart actually restores push diagnostics for
    /// that server, so clearing this on a later respawn attempt would
    /// misreport the cache as fresh again.
    push_degraded: HashSet<ServerId>,
    /// Workspace-indexing readiness per server, driven by recognized
    /// out-of-band signals (rust-analyzer's `experimental/serverStatus`, and
    /// a generic `$/progress` `begin`/`end` sequence) rather than the
    /// `initialize`/`initialized` handshake. See
    /// `Self::observe_indexing_signal` and [`Self::observe_progress`].
    indexing: IndexingTracker,
}

impl Default for NotificationCache {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationCache {
    /// Create a new notification cache.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: HashMap::with_capacity(32),
            order: HashMap::new(),
            files: HashMap::new(),
            next_diagnostic_seq: 0,
            next_pull_ticket: 0,
            pull_sources: HashMap::new(),
            clear_epochs: HashMap::new(),
            diagnostics_route_count: None,
            empty_diagnostics_count: 0,
            recent_evictions: EvictionRecord::default(),
            eviction_marks: EvictionMarks::default(),
            documents: None,
            logs: ServerFeed::new(),
            messages: ServerFeed::new(),
            push_degraded: HashSet::new(),
            indexing: IndexingTracker::new(),
        }
    }

    /// Configure how many diagnostics-route servers share the global
    /// `MAX_DIAGNOSTIC_ENTRIES` budget.
    ///
    /// Each server's fair share becomes `MAX_DIAGNOSTIC_ENTRIES / count`
    /// (minimum 1). This does not cap any server's entries by itself -- the
    /// aggregate cache is only ever trimmed once it reaches
    /// `MAX_DIAGNOSTIC_ENTRIES` total -- it only decides, at that point,
    /// which server's oldest entry is the one that gets evicted. Call once
    /// after server registration completes and before diagnostics start
    /// flowing, to pre-account for servers that are registered but have not
    /// published anything yet. If never called, `per_server_budget` derives
    /// the count from the number of servers currently holding at least one
    /// entry instead (#283) -- a consumer that forgets to call this still
    /// gets fair-share partitioning once more than one server has written an
    /// entry, rather than silently handing the whole budget to a single
    /// early publisher.
    pub(crate) fn set_diagnostics_route_count(&mut self, count: usize) {
        self.diagnostics_route_count = Some(count.max(1));
    }

    #[cfg(test)]
    pub(crate) const fn configured_route_count(&self) -> Option<usize> {
        self.diagnostics_route_count
    }

    /// Current per-server fair share of `MAX_DIAGNOSTIC_ENTRIES`, divided
    /// evenly across the configured server count and floored at 1 so a
    /// large server count can never reduce a server's share to zero.
    ///
    /// Uses the explicit count from [`Self::set_diagnostics_route_count`]
    /// when set; otherwise falls back to the number of servers whose
    /// `order` entry is non-empty (#283) -- matching
    /// `server_to_evict_from`'s own `!order.is_empty()` filter, so a server
    /// that has been fully evicted or reassigned away from (an empty but
    /// still-present order map) is not double-counted in the denominator.
    /// Both are floored at 1 so a fresh cache with no entries and no
    /// explicit count yet still yields a usable budget instead of dividing
    /// by zero.
    ///
    /// This is a tie-breaker for eviction, not a hard per-server cap: a
    /// server may hold more than its fair share of entries at any time, as
    /// long as the aggregate across all servers stays within
    /// `MAX_DIAGNOSTIC_ENTRIES` (#276).
    fn per_server_budget(&self) -> usize {
        let count = self
            .diagnostics_route_count
            .unwrap_or_else(|| {
                self.order
                    .values()
                    .filter(|order| !order.is_empty())
                    .count()
            })
            .max(1);
        MAX_DIAGNOSTIC_ENTRIES
            .checked_div(count)
            .unwrap_or(1)
            .max(1)
    }

    /// Picks which server's oldest entry to evict once the aggregate cache
    /// is full: whichever registered server holds the most entries, if that
    /// exceeds its fair share ([`Self::per_server_budget`]) -- so a noisy
    /// server can only ever evict its own entries, never a quiet server's
    /// that is still within its share (#266). If every server (including
    /// `writer`) is within its share, falls back to `writer`'s own oldest
    /// entry, since it is the one currently growing. Falls back further, to
    /// whichever server holds the most entries regardless of share, only in
    /// the edge case where `writer` has no entries of its own yet (its very
    /// first write) while the aggregate is already full purely from other
    /// servers each individually within their share -- otherwise there
    /// would be nothing to evict from and the aggregate cap could be
    /// exceeded despite every server behaving fairly.
    ///
    /// Ties in entry count are broken by `ServerId`, not left to
    /// `HashMap`'s iteration order: `Iterator::max_by_key` returns the
    /// *last* equally-maximal element it sees, and a `HashMap`'s iteration
    /// order is randomized per process, so an `order.len()`-only key would
    /// make the eviction target for a genuine tie vary from run to run.
    /// Every candidate here is a distinct `order` key, so pairing
    /// the count with `id.as_str()` makes the sort key unique per server --
    /// no two entries can ever tie on the full key, which eliminates the
    /// non-determinism outright rather than just picking a fixed side of it.
    fn server_to_evict_from(&self, writer: &ServerId) -> Option<ServerId> {
        let largest = self
            .order
            .iter()
            .filter(|(_, order)| !order.is_empty())
            .max_by_key(|(id, order)| (order.len(), id.as_str()));

        let budget = self.per_server_budget();
        if let Some((id, order)) = largest
            && order.len() > budget
        {
            return Some(id.clone());
        }

        if self
            .order
            .get(writer)
            .is_some_and(|order| !order.is_empty())
        {
            return Some(writer.clone());
        }

        largest.map(|(id, _)| id.clone())
    }

    /// Whether the cached entry for `key` currently has an empty (`[]`)
    /// diagnostics list, i.e. an LSP server reporting a previously-tracked
    /// file as now clean. Derived directly from `entries` rather than
    /// from a separately maintained key set, so there is nothing else to
    /// keep in sync (#284).
    fn is_empty_entry(&self, key: &SlotKey) -> bool {
        self.entries
            .get(key)
            .is_some_and(|entry| entry.diagnostics.is_empty())
    }

    /// Whether `key` is a slot of the file `protect` names.
    fn is_protected(&self, key: &SlotKey, protect: Protect<'_>) -> bool {
        match protect {
            Protect::Nothing => false,
            Protect::File(file) => self
                .entries
                .get(key)
                .is_some_and(|entry| entry.file(key) == file),
        }
    }

    /// Oldest unprotected entry in `server`'s own order map whose diagnostics
    /// list is empty, if it has one.
    fn oldest_empty_entry_in(
        &self,
        server: &ServerId,
        protect: Protect<'_>,
    ) -> Option<(u64, SlotKey)> {
        let order = self.order.get(server)?;
        order
            .iter()
            .find(|(_, key)| self.is_empty_entry(key) && !self.is_protected(key, protect))
            .map(|(&seq, key)| (seq, key.clone()))
    }

    /// Oldest unprotected entry in `server`'s own order map.
    fn oldest_entry_in(&self, server: &ServerId, protect: Protect<'_>) -> Option<(u64, SlotKey)> {
        self.order
            .get(server)?
            .iter()
            .find(|(_, key)| !self.is_protected(key, protect))
            .map(|(&seq, key)| (seq, key.clone()))
    }

    /// Which single entry to remove next when the aggregate cache is full
    /// and a genuinely new URI needs room, returned as `(owner, seq, key)`
    /// so the caller can remove it from every index it appears in.
    ///
    /// [`Self::server_to_evict_from`] decides which server is fairness's
    /// primary target; this picks *which of that server's entries* to
    /// actually remove, preferring an empty (`[]`) one over its
    /// strictly-oldest entry wherever one can be found without disturbing a
    /// server that is within its own fair share (#284):
    ///
    /// 1. If the chosen victim itself holds an empty entry, evict its oldest
    ///    one -- a `[]` publish carries no diagnostic content to lose, so
    ///    this lets an older, still-meaningful entry from the same server
    ///    survive in its place.
    /// 2. Otherwise, if some *other* server that also exceeds
    ///    [`Self::per_server_budget`] holds an empty entry, evict that one
    ///    instead of destroying the chosen victim's real diagnostics (S1):
    ///    fairness only protects a server that is within its share, so an
    ///    over-share server's own clean entry is fair game regardless of
    ///    which over-share server `server_to_evict_from` happened to name.
    ///    Ties use the same `(count, id)` key as `server_to_evict_from`, for
    ///    the same determinism reason.
    /// 3. Otherwise -- no empty entry exists anywhere over-budget -- falls
    ///    back to the chosen victim's strictly-oldest entry, exactly as
    ///    before #284.
    ///
    /// Step 1/2's search is skipped entirely when `empty_diagnostics_count`
    /// is `0`, so the common steady state (a codebase full of real
    /// diagnostics, no clean-file churn) pays no extra cost over a plain
    /// oldest-first lookup (#284).
    ///
    /// Entries of the file `protect` names are never picked: a pull write
    /// must not evict the same file's pushed slot it is merged with. When the
    /// chosen server has nothing else, the largest other server's oldest
    /// unprotected entry is taken instead.
    fn entry_to_evict(
        &self,
        writer: &ServerId,
        protect: Protect<'_>,
    ) -> Option<(ServerId, u64, SlotKey)> {
        let evict_from = self.server_to_evict_from(writer)?;

        if self.empty_diagnostics_count > 0 {
            if let Some((seq, key)) = self.oldest_empty_entry_in(&evict_from, protect) {
                return Some((evict_from, seq, key));
            }

            let budget = self.per_server_budget();
            let cross_server_pick = self
                .order
                .iter()
                .filter(|(id, order)| order.len() > budget && *id != &evict_from)
                .filter_map(|(id, order)| {
                    self.oldest_empty_entry_in(id, protect)
                        .map(|(seq, key)| (id, order.len(), seq, key))
                })
                .max_by_key(|(id, len, ..)| (*len, id.as_str()));

            if let Some((id, _, seq, key)) = cross_server_pick {
                return Some((id.clone(), seq, key));
            }
        }

        if let Some((seq, key)) = self.oldest_entry_in(&evict_from, protect) {
            return Some((evict_from, seq, key));
        }
        self.order
            .iter()
            .filter(|(id, _)| *id != &evict_from)
            .filter_map(|(id, order)| {
                self.oldest_entry_in(id, protect)
                    .map(|(seq, key)| (id, order.len(), seq, key))
            })
            .max_by_key(|(id, len, ..)| (*len, id.as_str()))
            .map(|(id, _, seq, key)| (id.clone(), seq, key))
    }

    /// Store diagnostics for a document published by `server_id`, indexed
    /// under its canonical file so every spelling of one file is read back as
    /// the union of what each published.
    ///
    /// Each diagnostic's `message` is truncated to `MAX_ENTRY_TEXT_BYTES`,
    /// and the whole list is bounded to `MAX_DIAGNOSTICS_ENTRY_BYTES`
    /// serialized bytes, before storing (#311). When that bound requires
    /// dropping diagnostics, the *survivors* come back sorted by severity
    /// ([`ReportedSeverity`] order: `ERROR` first, a diagnostic without a
    /// severity counting as information), not in the original
    /// publish/file-position order -- see [`Self::diagnostics`].
    ///
    /// If diagnostics already exist for the URI, they are replaced and the
    /// entry is repositioned to the back of its owner's eviction order, so
    /// a URI republished on every edit is tracked as most-recently-written
    /// and evicted last, not first -- and, since it is not a new distinct
    /// URI, never triggers eviction on its own.
    ///
    /// Eviction is work-conserving (#276): storing diagnostics for a
    /// genuinely new URI only evicts an existing entry once the *aggregate*
    /// across every server reaches `MAX_DIAGNOSTIC_ENTRIES`, and then only
    /// the least-recently-written entry of whichever server most exceeds its
    /// fair share, or -- per the fallbacks documented on
    /// `server_to_evict_from` -- the writer's own oldest entry when no
    /// server exceeds its share. A quieter, non-writer server that is within
    /// its fair share is never touched, outside the narrow edge case also
    /// documented there. This lets a single active server use the full
    /// aggregate budget while other registered servers are idle, instead of
    /// being capped at a static equal split regardless of how much of it
    /// they actually use. Which exact entry is removed is further refined by
    /// emptiness -- see the private `entry_to_evict` (#284).
    ///
    /// An empty publish replaces only its own source's entry. At most
    /// `MAX_SOURCES_PER_FILE` spellings are kept per file: a further alias is
    /// dropped before anything is stored, but the canonical spelling is always
    /// admitted, evicting the oldest alias, so a server fanning one file out
    /// cannot suppress the canonical publishes.
    ///
    /// The files whose entries were evicted to make room are returned so the
    /// caller can tell their subscribers (#649).
    pub(crate) fn write_published_diagnostics(
        &mut self,
        server_id: &ServerId,
        published: &PublishedDiagnosticsUri,
        version: Option<DocumentVersion>,
        diagnostics: BoundedDiagnostics,
    ) -> PushWrite {
        let source_key = SlotKey::pushed(DiagnosticsKey::of(published.source()));
        let canonical_key = DiagnosticsKey::of(published.canonical());
        let is_canonical_spelling = source_key.uri == canonical_key;

        let already_indexed = self
            .entries
            .get(&source_key)
            .is_some_and(|entry| entry.file(&source_key) == &canonical_key);
        let at_capacity = self.pushed_slot_count(&canonical_key) >= MAX_SOURCES_PER_FILE;
        if !already_indexed && at_capacity {
            let alias_to_evict = is_canonical_spelling
                .then(|| self.oldest_alias_source(&canonical_key))
                .flatten();
            let Some(oldest_alias) = alias_to_evict else {
                debug!(
                    source = %published.source().as_ref(),
                    canonical = %published.canonical().as_ref(),
                    max = MAX_SOURCES_PER_FILE,
                    "dropping diagnostics: published URIs already cached for the file"
                );
                return PushWrite::Dropped {
                    evicted: Vec::new(),
                };
            };
            self.evict_entry(&oldest_alias);
        }

        let diagnostics = diagnostics.into_vec();

        self.drop_superseded_pull(&canonical_key, published.canonical(), version);

        // A replacement leaves its previous owner's order map (the owner may
        // differ when the diagnostics route changed, e.g. on respawn) and
        // never needs room; only a genuinely new URI can trigger eviction.
        drop(self.take_entry(&source_key));
        let evicted = match self.make_room(server_id, Protect::Nothing) {
            Ok(evicted) => evicted,
            Err(NoRoom { evicted }) => {
                debug!(
                    source = %published.source().as_ref(),
                    "dropping diagnostics: no entry could be evicted to make room"
                );
                return PushWrite::Dropped { evicted };
            }
        };

        let seq = self.next_seq();
        let opening = self.document_opening(published.canonical());
        let spelling = if is_canonical_spelling {
            Spelling::Canonical
        } else {
            Spelling::Alias(canonical_key)
        };
        self.insert_entry(
            source_key,
            CachedEntry {
                uri: published.source().clone(),
                diagnostics,
                owner: server_id.clone(),
                seq,
                received: SystemTime::now(),
                origin: Origin::Pushed {
                    spelling,
                    version,
                    opening,
                    covered: Covered::default(),
                },
            },
        );
        PushWrite::Stored { evicted }
    }

    /// [`Self::write_published_diagnostics`] for tests that do not look at
    /// what the write evicted.
    #[cfg(test)]
    pub(crate) fn store_published_diagnostics(
        &mut self,
        server_id: &ServerId,
        published: &PublishedDiagnosticsUri,
        version: Option<i32>,
        diagnostics: Vec<LspDiagnostic>,
    ) {
        drop(self.write_published_diagnostics(
            server_id,
            published,
            version.map(DocumentVersion::new),
            BoundedDiagnostics::new(published.source(), diagnostics),
        ));
    }

    const fn next_seq(&mut self) -> u64 {
        let seq = self.next_diagnostic_seq;
        self.next_diagnostic_seq = self.next_diagnostic_seq.saturating_add(1);
        seq
    }

    /// Number of pushed slots (canonical and aliases) indexed under `file`.
    fn pushed_slot_count(&self, file: &DiagnosticsKey) -> usize {
        self.files.get(file).map_or_default(|slots| {
            slots
                .iter()
                .filter(|slot| slot.provenance == Provenance::Pushed)
                .count()
        })
    }

    /// Removes `file`'s pulled slot when a push shows that its content is
    /// older than the file, by [`pull_is_superseded`]'s rule.
    ///
    /// The document's synced version is read from the attached tracker for
    /// the server that owns the pulled slot; a push that carries a document
    /// version newer than the pulled one supersedes it without the tracker.
    fn drop_superseded_pull(
        &mut self,
        file: &DiagnosticsKey,
        canonical: &Uri,
        pushed_version: Option<DocumentVersion>,
    ) {
        let slot = SlotKey::pulled(file.clone());
        let Some(entry) = self.entries.get(&slot) else {
            return;
        };
        let Origin::Pulled { state: pulled, .. } = entry.origin else {
            return;
        };
        let owner = entry.owner.clone();
        let sync = self.document_sync(&owner, canonical);
        if pull_is_superseded(pulled, pushed_version, sync) {
            debug!(
                uri = %canonical.as_ref(),
                ?pulled,
                ?pushed_version,
                ?sync,
                "dropping the pulled diagnostics: superseded by a push"
            );
            drop(self.take_entry(&slot));
        }
    }

    /// The document state the pulled slot of `file` answers, when `server`
    /// owns that slot.
    ///
    /// Read-only: lets a caller tell whether a pull of the tracked document
    /// as it is now would add anything the slot does not already hold.
    pub(crate) fn pulled_stamp(&self, server: &ServerId, file: &Uri) -> Option<DocumentStamp> {
        let entry = self
            .entries
            .get(&SlotKey::pulled(DiagnosticsKey::of(file)))?;
        match entry.origin {
            Origin::Pulled { state, .. } if entry.owner == *server => Some(state),
            Origin::Pulled { .. } | Origin::Pushed { .. } => None,
        }
    }

    /// Attaches the document tracker whose synced versions decide whether a
    /// push supersedes a pulled slot. Without one, only a push carrying a
    /// newer document version does.
    pub(crate) fn attach_documents(&mut self, documents: Arc<DocumentTracker>) {
        self.documents = Some(documents);
    }

    /// What the attached tracker says about the document `canonical` names,
    /// for `owner`.
    fn document_sync(&self, owner: &ServerId, canonical: &Uri) -> DocumentSync {
        let Some(documents) = &self.documents else {
            return DocumentSync::Unattached;
        };
        uri_to_path(canonical)
            .and_then(|path| documents.stamp(&path, owner))
            .map_or(DocumentSync::NotOpen, DocumentSync::Synced)
    }

    /// Which opening of the document `canonical` names the attached tracker
    /// holds, `None` when none is attached or it is not open.
    fn document_opening(&self, canonical: &Uri) -> Option<Opening> {
        let path = uri_to_path(canonical)?;
        self.documents.as_ref()?.opening(&path)
    }

    /// Issues the claim a pull of `server`'s diagnostics for a document at
    /// `version` needs to redeem in [`Self::store_pulled_diagnostics_with`].
    ///
    /// Taken before the request is sent: the ticket orders concurrent pulls
    /// of one file and the epoch exposes a clear that happened meanwhile.
    pub(crate) fn begin_pull(&mut self, server: &ServerId, version: DocumentVersion) -> PullStamp {
        let ticket = PullTicket(self.next_pull_ticket);
        self.next_pull_ticket = self.next_pull_ticket.saturating_add(1);
        PullStamp {
            ticket,
            epoch: self.clear_epochs.get(server).copied().unwrap_or_default(),
            version,
        }
    }

    /// [`Self::store_pulled_diagnostics_with`], always taking the snapshot.
    #[cfg(test)]
    pub(crate) fn store_pulled_diagnostics(
        &mut self,
        server_id: &ServerId,
        file: &Uri,
        stamp: PullStamp,
        check: VersionCheck,
        items: BoundedDiagnostics,
    ) -> PullWrite {
        self.store_pulled_diagnostics_with(
            server_id,
            file,
            stamp,
            check,
            items,
            SnapshotBefore::Take,
        )
    }

    /// Stores a `textDocument/diagnostic` report as `file`'s pulled slot,
    /// next to whatever the server pushed for it.
    ///
    /// The report is discarded unless `stamp`'s ticket is newer than the one
    /// stored, the server's diagnostics were not cleared since the stamp was
    /// issued, and `check` says the document still has the stamped version.
    /// Capacity evictions leave the written file's own slots alone and are
    /// returned so the caller can tell their subscribers.
    ///
    /// A slot that was evicted between two pulls no longer carries a ticket,
    /// so an older pull can then be stored; the next pull replaces it.
    ///
    /// The "before" snapshot of a replaced slot is taken only when `before`
    /// says so: cloning a file's entries is wasted when no subscriber will
    /// compare views.
    pub(crate) fn store_pulled_diagnostics_with(
        &mut self,
        server_id: &ServerId,
        file: &Uri,
        stamp: PullStamp,
        check: VersionCheck,
        items: BoundedDiagnostics,
        before: SnapshotBefore,
    ) -> PullWrite {
        let discard = |reason, items| PullWrite::Discarded {
            reason,
            evicted: Vec::new(),
            items,
        };
        if stamp.epoch
            != self
                .clear_epochs
                .get(server_id)
                .copied()
                .unwrap_or_default()
        {
            return discard(Discard::ServerCleared, items);
        }
        if check == VersionCheck::Moved {
            return discard(Discard::VersionMoved, items);
        }
        let file_key = DiagnosticsKey::of(file);
        let slot_key = SlotKey::pulled(file_key.clone());
        if self.entries.get(&slot_key).is_some_and(|stored| {
            matches!(stored.origin, Origin::Pulled { ticket, .. } if ticket >= stamp.ticket)
        }) {
            return discard(Discard::OlderTicket, items);
        }

        let state = DocumentStamp::new(self.document_opening(file), stamp.version);
        let same_state = self.entries.get(&slot_key).is_some_and(|entry| {
            entry.diagnostics == items.as_slice()
                && matches!(entry.origin, Origin::Pulled { state: stored, .. } if stored == state)
        });
        let gained = self.coverage_gained(&slot_key);
        let slot = if same_state && gained.is_empty() {
            SlotChange::Identical
        } else {
            SlotChange::Replaced {
                before: (before == SnapshotBefore::Take).then(|| self.diagnostic_sources(file)),
            }
        };

        drop(self.take_entry_with_coverage(&slot_key, gained));
        let evicted = match self.make_room(server_id, Protect::File(&file_key)) {
            Ok(evicted) => evicted,
            Err(NoRoom { evicted }) => {
                return PullWrite::Discarded {
                    reason: Discard::NoRoom,
                    evicted,
                    items,
                };
            }
        };

        if !items.as_slice().is_empty() {
            self.learn_pull_sources(server_id, items.as_slice());
        }
        let seq = self.next_seq();
        self.insert_entry(
            slot_key,
            CachedEntry {
                uri: file.clone(),
                diagnostics: items.into_vec(),
                owner: server_id.clone(),
                seq,
                received: SystemTime::now(),
                origin: Origin::Pulled {
                    ticket: stamp.ticket,
                    state,
                },
            },
        );
        PullWrite::Stored { slot, evicted }
    }

    /// Stores `diagnostics` as `file`'s pulled slot at document version 1, as
    /// an answered, current pull would.
    #[cfg(test)]
    pub(crate) fn store_pulled_for_test(
        &mut self,
        server_id: &ServerId,
        file: &Uri,
        diagnostics: Vec<LspDiagnostic>,
    ) {
        let stamp = self.begin_pull(server_id, DocumentVersion::FIRST);
        drop(self.store_pulled_diagnostics(
            server_id,
            file,
            stamp,
            VersionCheck::Current,
            BoundedDiagnostics::new(file, diagnostics),
        ));
    }

    /// Stores `uri`'s diagnostics as the canonical spelling of its own file.
    #[cfg(test)]
    pub(crate) fn store_diagnostics(
        &mut self,
        server_id: &ServerId,
        uri: &Uri,
        version: Option<i32>,
        diagnostics: Vec<LspDiagnostic>,
    ) {
        let published = PublishedDiagnosticsUri::for_test(uri.clone(), uri.clone());
        self.store_published_diagnostics(server_id, &published, version, diagnostics);
    }

    /// Adds `entry` under `key`, which must not be cached yet, to every
    /// index. Together with [`Self::take_entry`] the only code that touches
    /// `order`, `files` and `empty_diagnostics_count`.
    fn insert_entry(&mut self, key: SlotKey, entry: CachedEntry) {
        debug_assert!(!self.entries.contains_key(&key));
        debug_assert_eq!(key.provenance, entry.origin.provenance());
        self.eviction_marks.forget_file(entry.file(&key));
        self.order
            .entry(entry.owner.clone())
            .or_default()
            .insert(entry.seq, key.clone());
        self.files
            .entry(entry.file(&key).clone())
            .or_default()
            .insert(key.clone());
        if entry.diagnostics.is_empty() {
            self.empty_diagnostics_count = self.empty_diagnostics_count.saturating_add(1);
        }
        self.entries.insert(key, entry);
    }

    /// Removes the entry cached under `key` from every index and returns it.
    ///
    /// The one place a pulled slot leaves the cache (replacement, a superseding
    /// push, eviction, a server clear): before it goes, the pushed entries it
    /// answered for are marked as covered, so no exit path can lose the
    /// evidence that a later read needs to drop what the pull already fixed.
    fn take_entry(&mut self, key: &SlotKey) -> Option<CachedEntry> {
        let gained = if key.provenance == Provenance::Pulled {
            self.coverage_gained(key)
        } else {
            Vec::new()
        };
        self.take_entry_with_coverage(key, gained)
    }

    /// [`Self::take_entry`] with the coverage `key`'s slot gains already
    /// computed, for a caller that needed it before removing the entry.
    fn take_entry_with_coverage(
        &mut self,
        key: &SlotKey,
        gained: Vec<(SlotKey, BTreeSet<usize>)>,
    ) -> Option<CachedEntry> {
        for (pushed, gained) in gained {
            if let Some(CachedEntry {
                origin: Origin::Pushed { covered, .. },
                ..
            }) = self.entries.get_mut(&pushed)
            {
                covered.0.extend(gained);
            }
        }
        let entry = self.entries.remove(key)?;
        if let Some(order) = self.order.get_mut(&entry.owner) {
            order.remove(&entry.seq);
        }
        let file = entry.file(key);
        if let Some(members) = self.files.get_mut(file) {
            members.remove(key);
            if members.is_empty() {
                self.files.remove(file);
            }
        }
        if entry.diagnostics.is_empty() {
            self.empty_diagnostics_count = self.empty_diagnostics_count.saturating_sub(1);
        }
        Some(entry)
    }

    /// What the pulled slot `slot` would add to the coverage of the pushed
    /// entries of its file: for each same-server pushed entry at the slot's
    /// document version (and opening), the indices of items that are the same
    /// problem as one the pull reported.
    fn coverage_gained(&self, slot: &SlotKey) -> Vec<(SlotKey, BTreeSet<usize>)> {
        let Some(pulled) = self.entries.get(slot) else {
            return Vec::new();
        };
        let Origin::Pulled { state, .. } = &pulled.origin else {
            return Vec::new();
        };
        let Some(members) = self.files.get(&slot.uri) else {
            return Vec::new();
        };
        let index = PulledIndex::new(&pulled.diagnostics);
        members
            .iter()
            .filter(|key| key.provenance == Provenance::Pushed)
            .filter_map(|key| {
                let entry = self.entries.get(key)?;
                let Origin::Pushed {
                    opening: pushed_opening,
                    covered,
                    ..
                } = &entry.origin
                else {
                    return None;
                };
                let same_state = entry.owner == pulled.owner
                    && entry.origin.version() == Some(state.version())
                    && pushed_opening.is_none_or(|pushed| Some(pushed) == state.opening());
                if !same_state {
                    return None;
                }
                let gained: BTreeSet<usize> = entry
                    .diagnostics
                    .iter()
                    .enumerate()
                    .filter(|(position, diagnostic)| {
                        !covered.0.contains(position) && index.contains_same_problem(diagnostic)
                    })
                    .map(|(position, _)| position)
                    .collect();
                (!gained.is_empty()).then(|| (key.clone(), gained))
            })
            .collect()
    }

    /// Remembers the `source` values of a non-empty full pull report of
    /// `owner`, up to `MAX_LEARNED_PULL_SOURCES`.
    fn learn_pull_sources(&mut self, owner: &ServerId, items: &[LspDiagnostic]) {
        let learned = self.pull_sources.entry(owner.clone()).or_default();
        for source in items.iter().filter_map(DiagnosticSource::of) {
            if learned.len() >= MAX_LEARNED_PULL_SOURCES {
                break;
            }
            if !learned.contains(&source) {
                learned.push(source);
            }
        }
    }

    /// Whether the pushed `entry` of the file `key` (read as `requested`) is
    /// older than the state the tracker last synced for its server, and which
    /// of its items the server's pull at that state does not repeat.
    ///
    /// An item is covered when a pull of the entry's own state reported the
    /// same problem (recorded when that pull's slot left the cache), or when
    /// its `source` is one the server's pull reports carry -- which is how
    /// a push-only flycheck item (`rustc`, `clippy`) stays visible: no pull
    /// ever reports that source. Nothing is excluded without a pulled slot of
    /// the same server at the synced state, and an entry of another opening
    /// is never covered by a learned source.
    fn push_freshness(
        &self,
        key: &DiagnosticsKey,
        requested: &Uri,
        entry: &CachedEntry,
    ) -> Freshness {
        let Origin::Pushed {
            opening, covered, ..
        } = &entry.origin
        else {
            return Freshness::Current;
        };
        let Some(version) = entry.origin.version() else {
            return Freshness::Current;
        };
        let DocumentSync::Synced(synced) = self.document_sync(&entry.owner, requested) else {
            return Freshness::Current;
        };
        let same_opening = opening.is_none_or(|opening| Some(opening) == synced.opening());
        if same_opening && version == synced.version() {
            return Freshness::Current;
        }
        let answered_at_synced_state =
            self.entries
                .get(&SlotKey::pulled(key.clone()))
                .is_some_and(|pulled| {
                    pulled.owner == entry.owner
                        && matches!(pulled.origin, Origin::Pulled { state, .. } if state == synced)
                });
        if !answered_at_synced_state {
            return Freshness::Current;
        }
        let mut covered = covered.clone();
        if same_opening && let Some(learned) = self.pull_sources.get(&entry.owner) {
            covered.0.extend(
                entry
                    .diagnostics
                    .iter()
                    .enumerate()
                    .filter(|(_, diagnostic)| {
                        DiagnosticSource::of(diagnostic)
                            .is_some_and(|source| learned.contains(&source))
                    })
                    .map(|(position, _)| position),
            );
        }
        Freshness::Superseded { covered }
    }

    /// Evicts entries until one more fits under `MAX_DIAGNOSTIC_ENTRIES`, on
    /// behalf of a write by `writer`, and returns the files whose slots were
    /// evicted.
    ///
    /// Ends `writer`'s eviction overflow first, since an accepted write does;
    /// the overflow is restored when no room can be made, so a refused write
    /// leaves it as it was. Slots of the file `protect` names are never evicted.
    fn make_room(
        &mut self,
        writer: &ServerId,
        protect: Protect<'_>,
    ) -> Result<Vec<DiagnosticsKey>, NoRoom> {
        let was_overflowed = self.eviction_marks.clear_overflow(writer);
        let mut evicted = Vec::new();
        while self.entries.len() >= MAX_DIAGNOSTIC_ENTRIES {
            let Some((_, _, victim)) = self.entry_to_evict(writer, protect) else {
                if was_overflowed {
                    self.eviction_marks.restore_overflow(writer);
                }
                return Err(NoRoom { evicted });
            };
            evicted.extend(self.evict_for_capacity(&victim));
        }
        Ok(evicted)
    }

    /// Removes the entry under `key` for good (eviction, alias replacement,
    /// server clear) and remembers an empty one in the replay ring, so a
    /// clear lost in a listen's lease gap is still replayed.
    fn evict_entry(&mut self, key: &SlotKey) {
        let Some(entry) = self.take_entry(key) else {
            return;
        };
        if entry.diagnostics.is_empty() {
            self.record_empty_eviction(entry.file(key).clone(), std::time::Instant::now());
        }
    }

    /// Evicts the entry under `key` to make room and returns its file, after
    /// remembering what was lost for [`Self::availability`].
    ///
    /// A clean entry is remembered only when it was the file's last one: while
    /// other slots of the file remain, they answer reads.
    fn evict_for_capacity(&mut self, key: &SlotKey) -> Option<DiagnosticsKey> {
        let entry = self.entries.get(key)?;
        let file = entry.file(key).clone();
        let owner = entry.owner.clone();
        let content = if entry.diagnostics.is_empty() {
            EvictedContent::Clean
        } else {
            EvictedContent::Lost
        };
        self.evict_entry(key);
        if content == EvictedContent::Lost || !self.files.contains_key(&file) {
            self.eviction_marks.record(file.clone(), owner, content);
        }
        Some(file)
    }

    fn record_empty_eviction(&mut self, file: DiagnosticsKey, now: std::time::Instant) {
        self.recent_evictions.record(file, now);
    }

    /// Whether `uri` had an empty entry removed within the replay window and
    /// has not been cached again since.
    fn was_recently_evicted(&self, uri: &Uri, now: std::time::Instant) -> bool {
        let key = DiagnosticsKey::of(uri);
        !self.has_diagnostics(uri) && self.recent_evictions.contains(&key, now)
    }

    /// Whether a `subscriptions/listen` attaching now must be told about
    /// `uri`: it has cached diagnostics, or a clear for it was removed
    /// recently enough that a client re-attaching after a lease gap may have
    /// missed it.
    pub(crate) fn is_listen_replayable(&self, uri: &Uri) -> bool {
        self.has_diagnostics(uri) || self.was_recently_evicted(uri, std::time::Instant::now())
    }

    /// Panics unless `order`, `files` and `empty_diagnostics_count` describe
    /// exactly the cached entries.
    #[cfg(test)]
    fn assert_consistent(&self) {
        let mut ordered = 0;
        for (server, order) in &self.order {
            for (seq, key) in order {
                let entry = self
                    .entries
                    .get(key)
                    .unwrap_or_else(|| panic!("ordered key has no entry"));
                assert_eq!((&entry.owner, entry.seq), (server, *seq));
                ordered += 1;
            }
        }
        assert_eq!(ordered, self.entries.len(), "order and entries diverge");

        let mut filed = 0;
        for (file, members) in &self.files {
            assert!(!members.is_empty(), "empty file set kept");
            for key in members {
                let entry = self
                    .entries
                    .get(key)
                    .unwrap_or_else(|| panic!("filed key has no entry"));
                assert_eq!(entry.file(key), file);
                filed += 1;
            }
        }
        assert_eq!(filed, self.entries.len(), "files and entries diverge");

        let empty = self
            .entries
            .values()
            .filter(|entry| entry.diagnostics.is_empty())
            .count();
        assert_eq!(empty, self.empty_diagnostics_count);

        let marks = &self.eviction_marks;
        let ordered: usize = marks.order.values().map(BTreeMap::len).sum();
        assert_eq!(marks.by_file.len(), ordered, "marks diverge");
        for (owner, owned) in &marks.order {
            assert!(owned.len() <= MAX_EVICTION_MARKS);
            for (seq, file) in owned {
                let mark = marks.by_file.get(file).expect("ordered file has a mark");
                assert_eq!((&mark.owner, mark.seq), (owner, *seq));
            }
        }
    }

    /// The least recently written non-canonical source indexed under
    /// `canonical_key`.
    fn oldest_alias_source(&self, canonical_key: &DiagnosticsKey) -> Option<SlotKey> {
        self.files
            .get(canonical_key)?
            .iter()
            .filter_map(|source| {
                let entry = self.entries.get(source)?;
                matches!(
                    entry.origin,
                    Origin::Pushed {
                        spelling: Spelling::Alias(_),
                        ..
                    }
                )
                .then_some((entry.seq, source))
            })
            .min_by_key(|(seq, _)| *seq)
            .map(|(_, source)| source.clone())
    }

    /// Keys of every entry cached for the file `key` names: its indexed
    /// slots plus a pushed entry stored directly under `key` itself.
    fn source_keys(&self, key: &DiagnosticsKey) -> BTreeSet<SlotKey> {
        let mut keys: BTreeSet<SlotKey> =
            self.files.get(key).into_iter().flatten().cloned().collect();
        let direct = SlotKey::pushed(key.clone());
        if self.entries.contains_key(&direct) {
            keys.insert(direct);
        }
        keys
    }

    /// Drops every pushed and pulled entry of the file `uri` names, whatever
    /// spelling it was published under, for a file that no longer exists.
    ///
    /// An empty entry stays replayable to a late `subscriptions/listen`, and
    /// capacity eviction marks are left alone. Returns whether anything was
    /// removed, so the caller knows whether to announce the resource.
    ///
    /// # Examples
    ///
    /// ```
    /// use lsp_types::Uri;
    /// use mcpls_core::bridge::NotificationCache;
    ///
    /// let mut cache = NotificationCache::new();
    /// assert!(!cache.forget_file(&Uri::from("file:///gone.rs".to_owned())));
    /// ```
    pub fn forget_file(&mut self, uri: &Uri) -> bool {
        let keys = self.source_keys(&DiagnosticsKey::of(uri));
        for key in &keys {
            self.evict_entry(key);
        }
        !keys.is_empty()
    }

    /// Store a log entry sent by `server`.
    ///
    /// Maintains a maximum of `MAX_LOG_ENTRIES` entries per server, removing
    /// that server's oldest when full. `message` is truncated to
    /// `MAX_ENTRY_TEXT_BYTES` before storing.
    pub(crate) fn store_log(&mut self, server: &ServerId, level: LogLevel, message: String) {
        let entry = LogEntry {
            server: server.clone(),
            level,
            message: truncate_string(message, MAX_ENTRY_TEXT_BYTES),
            timestamp: Timestamp::now(),
        };
        self.logs.push(server.clone(), entry);
    }

    /// Store a message sent by `server`.
    ///
    /// Maintains a maximum of `MAX_SERVER_MESSAGES` entries per server,
    /// removing that server's oldest when full. `message` is truncated to
    /// `MAX_ENTRY_TEXT_BYTES` before storing.
    pub(crate) fn store_message(
        &mut self,
        server: &ServerId,
        message_type: LogLevel,
        message: String,
    ) {
        let msg = ServerMessage {
            server: server.clone(),
            message_type,
            message: truncate_string(message, MAX_ENTRY_TEXT_BYTES),
            timestamp: Timestamp::now(),
        };
        self.messages.push(server.clone(), msg);
    }

    /// Record a workspace-readiness signal from an unrecognized/custom LSP
    /// notification (`LspNotification::Other`), updating `server_id`'s
    /// tracked [`IndexingState`] if the notification is one this cache
    /// understands.
    ///
    /// Currently recognizes rust-analyzer's `experimental/serverStatus`
    /// notification: a `quiescent` boolean of `false` marks the
    /// server [`IndexingState::Loading`], `true` marks it
    /// [`IndexingState::Ready`]. Any other method, or a `serverStatus`
    /// payload missing/malformed the field, leaves the current state
    /// untouched rather than erroring -- an unrecognized signal is
    /// equivalent to no signal.
    ///
    /// Once a server reaches [`IndexingState::Ready`] it never regresses on
    /// its own: this only tracks the *initial* workspace load, not later
    /// re-indexing triggered by large-scale file changes. See
    /// [`Self::reset_indexing_state`] for the one case that does move a
    /// server back out of `Ready`/`Loading`.
    pub(crate) fn observe_indexing_signal(
        &mut self,
        server_id: &ServerId,
        method: &str,
        params: Option<&serde_json::Value>,
    ) {
        self.indexing
            .observe_server_status(server_id, method, params);
    }

    /// Record a `$/progress` notification toward `server_id`'s tracked
    /// [`IndexingState`] -- the generic LSP counterpart to
    /// `Self::observe_indexing_signal`'s rust-analyzer-specific
    /// `experimental/serverStatus`. See
    /// [`crate::bridge::indexing::IndexingTracker::observe_progress`] for
    /// the full begin/end/settle/latch transition rules.
    pub(crate) fn observe_progress(
        &mut self,
        server_id: &ServerId,
        params: &lsp_types::ProgressParams,
    ) {
        self.indexing.observe_progress(server_id, params);
    }

    /// Configure `server_id`'s [`IndexingPolicy`] -- see
    /// [`crate::bridge::indexing::IndexingTracker::set_policy`].
    pub(crate) fn set_indexing_policy(&mut self, server_id: ServerId, policy: IndexingPolicy) {
        self.indexing.set_policy(server_id, policy);
    }

    /// Whether a request to `server_id` waits for its load to settle -- see
    /// [`crate::bridge::indexing::IndexingTracker::settles`].
    pub(crate) fn settles(&self, server_id: &ServerId) -> bool {
        self.indexing.settles(server_id)
    }

    /// Current tracked workspace-indexing readiness for `server_id`.
    ///
    /// Returns [`IndexingState::Unknown`] for a server no readiness signal
    /// has ever been observed for -- see `Self::observe_indexing_signal`.
    ///
    /// A `Loading` entry older than `INDEXING_STALENESS_BOUND` is read
    /// back as `Unknown` rather than `Loading`: this is the self-heal for a
    /// `quiescent: true` notification dropped by a full channel, or a
    /// server that stalled mid-index, applied at *read* time based on the
    /// signal's own age so it can never be triggered by (and can never
    /// affect) any individual caller's own wait -- see
    /// `Translator::wait_for_indexing_ready`.
    #[must_use]
    pub fn indexing_state(&self, server_id: &ServerId) -> IndexingState {
        self.indexing.state(server_id)
    }

    /// Reset `server_id`'s tracked [`IndexingState`] as `reset` says;
    /// [`IndexingReset::Forget`] reverts it to [`IndexingState::Unknown`],
    /// [`IndexingReset::AwaitReplacement`] to [`IndexingState::Loading`] until
    /// the replacement's first signal when the server has reported one before.
    ///
    /// `Translator::respawn_if_dead` calls this after replacing a crashed
    /// server's process, since the new process starts indexing from
    /// scratch and has sent no signal of its own yet -- a stale
    /// `Ready`/`Loading` carried over from the crashed connection must not
    /// leak into requests routed to its replacement. This is the only
    /// production caller: a timed-out [`Self::indexing_state`] read does
    /// *not* call this, so one caller's wait can never affect another's.
    pub(crate) fn reset_indexing_state(&mut self, server_id: &ServerId, reset: IndexingReset) {
        self.indexing.reset(server_id, reset);
    }

    /// Get diagnostics for a document URI.
    ///
    /// If the stored list was ever truncated by `store_published_diagnostics`'s
    /// `MAX_DIAGNOSTICS_ENTRY_BYTES` cap (#311), the diagnostics here are in
    /// severity order (`ERROR` first), not the original publish/file-position
    /// order -- callers that assume file-position order should not rely on
    /// it after a cap-triggered truncation.
    ///
    /// Looks up the pushed entry stored under exactly `uri`. A file reachable
    /// through symlinks may have its diagnostics spread over several
    /// published URIs, and a pull may have stored its own list next to them;
    /// use [`Self::diagnostic_sources`] to read the union.
    #[inline]
    #[must_use]
    pub fn diagnostics(&self, uri: &Uri) -> Option<DiagnosticInfo> {
        self.entries
            .get(&SlotKey::pushed(DiagnosticsKey::of(uri)))
            .map(CachedEntry::info)
    }

    /// The pushed publishes `server` made for the file `uri` names, under
    /// every spelling, each as the server sent it (at most 8, unmerged).
    pub(crate) fn pushed_diagnostics_of(
        &self,
        uri: &Uri,
        server: &ServerId,
    ) -> Vec<DiagnosticInfo> {
        self.source_keys(&DiagnosticsKey::of(uri))
            .into_iter()
            .filter(|key| key.provenance == Provenance::Pushed)
            .filter_map(|key| self.entries.get(&key))
            .filter(|entry| entry.owner == *server)
            .map(CachedEntry::info)
            .collect()
    }

    /// Snapshot of every entry cached for the file `uri` names, to be
    /// [merged](DiagnosticSources::merge) after the cache lock is released.
    ///
    /// Clones the entries (at most 8 pushed and 1 pulled, each bounded to
    /// 1 MiB) so the merge can run without the lock.
    ///
    /// # Examples
    ///
    /// ```
    /// use lsp_types::Uri;
    /// use mcpls_core::bridge::NotificationCache;
    ///
    /// let cache = NotificationCache::new();
    /// let uri = Uri::from("file:///workspace/main.rs".to_owned());
    /// let snapshot = cache.diagnostic_sources(&uri);
    /// // Merge once the cache lock has been released.
    /// assert!(snapshot.merge().is_none());
    /// ```
    #[must_use]
    pub fn diagnostic_sources(&self, uri: &Uri) -> DiagnosticSources {
        let key = DiagnosticsKey::of(uri);
        let entries = self
            .source_keys(&key)
            .into_iter()
            .filter_map(|source| {
                let entry = self.entries.get(&source)?;
                Some(SourceEntry {
                    info: entry.info(),
                    origin: SourceOrigin::from(&entry.origin),
                    freshness: self.push_freshness(&key, uri, entry),
                })
            })
            .collect();
        DiagnosticSources {
            requested: uri.clone(),
            entries,
        }
    }

    /// Whether any diagnostics entry (possibly empty) is cached for the file
    /// `uri` names, under any of its published URIs.
    ///
    /// # Examples
    ///
    /// ```
    /// use lsp_types::Uri;
    /// use mcpls_core::bridge::NotificationCache;
    ///
    /// let cache = NotificationCache::new();
    /// let uri = Uri::from("file:///workspace/main.rs".to_owned());
    /// assert!(!cache.has_diagnostics(&uri));
    /// ```
    #[must_use]
    pub fn has_diagnostics(&self, uri: &Uri) -> bool {
        let key = DiagnosticsKey::of(uri);
        self.entries.contains_key(&SlotKey::pushed(key.clone())) || self.files.contains_key(&key)
    }

    /// Whether the cache has an answer for the file `uri` names, read for the
    /// diagnostics server `route`.
    ///
    /// An entry, or the memory that capacity eviction removed only clean
    /// entries of the file, is [`DiagnosticsAvailability::Published`]. Lost
    /// diagnostics, or no trace of the file although eviction forgot some of
    /// `route`'s files, is [`DiagnosticsAvailability::Evicted`]. Anything else
    /// is [`DiagnosticsAvailability::Pending`]: nothing was published since
    /// the server started.
    ///
    /// # Examples
    ///
    /// ```
    /// use lsp_types::Uri;
    /// use mcpls_core::bridge::{DiagnosticsAvailability, NotificationCache};
    ///
    /// let cache = NotificationCache::new();
    /// let uri = Uri::from("file:///workspace/main.rs".to_owned());
    /// assert_eq!(cache.availability(&uri, None), DiagnosticsAvailability::Pending);
    /// ```
    #[must_use]
    pub fn availability(&self, uri: &Uri, route: Option<&ServerId>) -> DiagnosticsAvailability {
        if self.has_diagnostics(uri) {
            return DiagnosticsAvailability::Published;
        }
        match self.eviction_marks.content(&DiagnosticsKey::of(uri)) {
            Some(EvictedContent::Clean) => DiagnosticsAvailability::Published,
            Some(EvictedContent::Lost) => DiagnosticsAvailability::Evicted,
            None if route.is_some_and(|server| self.eviction_marks.has_overflowed(server)) => {
                DiagnosticsAvailability::Evicted
            }
            None => DiagnosticsAvailability::Pending,
        }
    }

    /// One URI per file with cached diagnostics, the canonical spelling where
    /// the server published under it, to read each with
    /// [`Self::diagnostic_sources`].
    pub(crate) fn diagnostic_files(&self) -> Vec<Uri> {
        self.files
            .iter()
            .map(|(file, slots)| {
                slots
                    .iter()
                    .filter(|slot| slot.uri == *file)
                    .find_map(|slot| self.entries.get(slot))
                    .map_or_else(|| Uri::from(file.0.clone()), |entry| entry.uri.clone())
            })
            .collect()
    }

    /// When the oldest non-empty report of the file `uri` names was stored.
    pub(crate) fn oldest_report(&self, uri: &Uri) -> Option<SystemTime> {
        self.source_keys(&DiagnosticsKey::of(uri))
            .into_iter()
            .filter_map(|key| self.entries.get(&key))
            .filter(|entry| !entry.diagnostics.is_empty())
            .map(|entry| entry.received)
            .min()
    }

    /// Whether capacity eviction dropped diagnostics that are still unknown.
    pub(crate) fn has_lost_diagnostics(&self) -> bool {
        self.eviction_marks.any_lost()
    }

    /// Server that published the currently cached diagnostics for `uri`, if
    /// any. Used to look up that server's negotiated position encoding for a
    /// cache-only read that has no live LSP round trip of its own to resolve
    /// one from.
    #[inline]
    #[must_use]
    pub fn diagnostics_owner(&self, uri: &Uri) -> Option<&ServerId> {
        let key = DiagnosticsKey::of(uri);
        self.entries
            .get(&SlotKey::pushed(key.clone()))
            .or_else(|| {
                let slots = self.files.get(&key)?;
                slots
                    .iter()
                    .filter(|slot| slot.provenance == Provenance::Pushed)
                    .chain(slots.iter())
                    .find_map(|source| self.entries.get(source))
            })
            .map(|entry| &entry.owner)
    }

    /// Stored log entries, oldest first; only those of `server` when given.
    ///
    /// # Examples
    ///
    /// ```
    /// use mcpls_core::bridge::NotificationCache;
    ///
    /// assert!(NotificationCache::new().logs(None).is_empty());
    /// ```
    #[must_use]
    pub fn logs(&self, server: Option<&ServerId>) -> Vec<&LogEntry> {
        self.logs.entries(server)
    }

    /// Stored server messages, oldest first; only those of `server` when given.
    ///
    /// # Examples
    ///
    /// ```
    /// use mcpls_core::bridge::NotificationCache;
    ///
    /// assert!(NotificationCache::new().messages(None).is_empty());
    /// ```
    #[must_use]
    pub fn messages(&self, server: Option<&ServerId>) -> Vec<&ServerMessage> {
        self.messages.entries(server)
    }

    /// Clear all diagnostics owned by a single server.
    ///
    /// Used when a server crashes and respawns: its own stale entries must
    /// be invalidated without disturbing any other server's cache entries
    /// (#266). Returns the keys of the cleared files so a caller can tell
    /// subscribers which resources changed (see [`diagnostics_cache_key`]).
    ///
    /// Also invalidates every pull of this server issued before the call, so
    /// a report answered by the replaced process is not stored afterwards.
    pub(crate) fn clear_server_diagnostics(&mut self, server_id: &ServerId) -> Vec<DiagnosticsKey> {
        let epoch = self.clear_epochs.entry(server_id.clone()).or_default();
        epoch.0 = epoch.0.saturating_add(1);
        self.eviction_marks.forget_server(server_id);
        self.pull_sources.remove(server_id);
        let Some(order) = self.order.remove(server_id) else {
            return Vec::new();
        };
        let mut cleared = Vec::with_capacity(order.len());
        for key in order.into_values() {
            if let Some(entry) = self.entries.get(&key) {
                cleared.push(entry.file(&key).clone());
            }
            self.evict_entry(&key);
        }
        cleared.sort_unstable();
        cleared.dedup();
        cleared
    }

    /// Records that publishes of `owner` for `files` never reached the cache
    /// (the delivery mailbox could not hold them), so those files read as lost
    /// diagnostics instead of `pending`, until the owner's next publish for
    /// them. The owner's older entries of such a file are removed: a newer
    /// publish exists that the cache cannot show, and older content must not
    /// pass for it.
    ///
    /// Returns the files whose view changed, for the caller to announce: those
    /// with an evicted entry or a newly recorded mark, each once, in key order.
    ///
    /// A publication whose canonical path is only the published spelling (the
    /// filesystem could not be asked) names the file of the entry cached under
    /// that spelling when there is one, so a symlinked file's real entry is
    /// the one that is evicted.
    pub(crate) fn record_lost_files(
        &mut self,
        owner: &ServerId,
        published: &[PublishedDiagnosticsUri],
    ) -> Vec<DiagnosticsKey> {
        let mut changed = BTreeSet::new();
        for publication in published {
            let file = self.lost_file(publication);
            if self.lose_file(&file, owner) {
                changed.insert(file);
            }
        }
        changed.into_iter().collect()
    }

    /// Removes `owner`'s pushed entries of `file` and marks the file lost
    /// unless another entry still answers for it; returns whether a read of
    /// the file changed.
    fn lose_file(&mut self, file: &DiagnosticsKey, owner: &ServerId) -> bool {
        let stale: Vec<SlotKey> = self
            .files
            .get(file)
            .into_iter()
            .flatten()
            .filter(|key| {
                key.provenance == Provenance::Pushed
                    && self
                        .entries
                        .get(key)
                        .is_some_and(|entry| entry.owner == *owner)
            })
            .cloned()
            .collect();
        let evicted = !stale.is_empty();
        for key in stale {
            self.evict_entry(&key);
        }
        let marked = !self.has_diagnostics_for(file)
            && self
                .eviction_marks
                .record(file.clone(), owner.clone(), EvictedContent::Lost);
        evicted || marked
    }

    /// Records that `owner` lost a publish whose file is unknown: every file
    /// it pushed diagnostics for reads as lost until it publishes again, and
    /// files it never published for read as evicted, as after
    /// [`Self::record_unnamed_loss`].
    ///
    /// Returns the files whose view changed, each once, in key order.
    pub(crate) fn record_unidentified_loss(&mut self, owner: &ServerId) -> Vec<DiagnosticsKey> {
        let files: BTreeSet<DiagnosticsKey> = self
            .order
            .get(owner)
            .into_iter()
            .flat_map(BTreeMap::values)
            .filter(|key| key.provenance == Provenance::Pushed)
            .filter_map(|key| self.entries.get(key).map(|entry| entry.file(key).clone()))
            .collect();
        let mut changed: BTreeSet<DiagnosticsKey> = self
            .eviction_marks
            .lose_clean_marks(owner)
            .into_iter()
            .collect();
        changed.extend(files.into_iter().filter(|file| self.lose_file(file, owner)));
        self.eviction_marks.restore_overflow(owner);
        changed.into_iter().collect()
    }

    /// The file a lost publication stands for.
    fn lost_file(&self, published: &PublishedDiagnosticsUri) -> DiagnosticsKey {
        let by_source = || {
            let key = SlotKey::pushed(DiagnosticsKey::of(published.source()));
            self.entries.get(&key).map(|entry| entry.file(&key).clone())
        };
        (published.form() == CanonicalForm::Fallback)
            .then(by_source)
            .flatten()
            .unwrap_or_else(|| DiagnosticsKey::of(published.canonical()))
    }

    /// Records that `owner` lost more publishes than the mailbox could name,
    /// as capacity eviction does.
    pub(crate) fn record_unnamed_loss(&mut self, owner: &ServerId) {
        self.eviction_marks.restore_overflow(owner);
    }

    /// Whether any entry is cached for the file `key` names.
    fn has_diagnostics_for(&self, key: &DiagnosticsKey) -> bool {
        self.files.contains_key(key) || self.entries.contains_key(&SlotKey::pushed(key.clone()))
    }

    /// Marks `server_id`'s push-based diagnostics as no longer live -- see
    /// the `push_degraded` field doc for why this is permanent for the life
    /// of the cache.
    pub(crate) fn mark_push_degraded(&mut self, server_id: &ServerId) {
        self.push_degraded.insert(server_id.clone());
    }

    /// Marks `server_id`'s push-based diagnostics as live again, after its
    /// notification pump was re-wired by a manual restart.
    pub(crate) fn clear_push_degraded(&mut self, server_id: &ServerId) {
        self.push_degraded.remove(server_id);
    }

    /// Whether `server_id`'s push-based diagnostics are known to be
    /// degraded (see [`Self::mark_push_degraded`]) -- callers such as
    /// `get_cached_diagnostics` and `read_resource` use this to flag a
    /// cache-only result as potentially incomplete rather than presenting it as
    /// current.
    #[inline]
    #[must_use]
    pub(crate) fn is_push_degraded(&self, server_id: &ServerId) -> bool {
        self.push_degraded.contains(server_id)
    }

    /// Get the number of documents with stored diagnostics.
    #[inline]
    #[must_use]
    #[cfg(test)]
    pub(crate) fn diagnostics_count(&self) -> usize {
        self.entries.len()
    }

    /// Get the number of stored log entries.
    #[inline]
    #[must_use]
    #[cfg(test)]
    pub(crate) fn logs_count(&self) -> usize {
        self.logs(None).len()
    }

    /// Get the number of stored server messages.
    #[inline]
    #[must_use]
    #[cfg(test)]
    pub(crate) fn messages_count(&self) -> usize {
        self.messages(None).len()
    }
}

/// Applies one lifecycle-lane notification to `cache`.
///
/// Only `$/progress` and the generic `Other` variant (which carries e.g.
/// rust-analyzer's `experimental/serverStatus`) ever travel on that lane,
/// since the notification lane handles diagnostics/log/showMessage instead
/// (see `LspClient::message_loop_inner`'s routing).
///
/// Shared by `diagnostics_pump`'s lifecycle-lane arm (wiring a freshly
/// spawned server's own pump) and `Translator::respawn_if_dead`'s
/// lifecycle-lane forwarding task (wiring a respawned server's replacement
/// process), so the two can't silently drift apart on which notification
/// variants feed which `NotificationCache` method.
///
/// Public because [`ServerLanes::lifecycle`](crate::lsp::ServerLanes::lifecycle)
/// is: whoever drains that receiver needs this as the sink that feeds the
/// indexing state.
///
/// # Examples
///
/// ```
/// use mcpls_core::bridge::{IndexingState, NotificationCache, apply_lifecycle_notification};
/// use mcpls_core::config::ServerId;
/// use mcpls_core::lsp::LspNotification;
///
/// let mut cache = NotificationCache::new();
/// let server_id = ServerId::from_static("rust");
/// apply_lifecycle_notification(
///     &mut cache,
///     &server_id,
///     LspNotification::Other {
///         method: "experimental/serverStatus".into(),
///         params: Some(serde_json::json!({"quiescent": true})),
///     },
/// );
/// assert_eq!(cache.indexing_state(&server_id), IndexingState::Ready);
/// ```
pub fn apply_lifecycle_notification(
    cache: &mut NotificationCache,
    server_id: &ServerId,
    notif: crate::lsp::LspNotification,
) {
    match notif {
        crate::lsp::LspNotification::Progress(params) => {
            cache.observe_progress(server_id, &params);
        }
        crate::lsp::LspNotification::Other { method, params } => {
            cache.observe_indexing_signal(server_id, &method, params.as_ref());
        }
        crate::lsp::LspNotification::PublishDiagnostics(_)
        | crate::lsp::LspNotification::LostPublish(_)
        | crate::lsp::LspNotification::LogMessage(_)
        | crate::lsp::LspNotification::ShowMessage(_) => {}
    }
}

/// Handles one lifecycle-lane notification of `server_id`: warns when a pinned
/// `tsserver` was ignored, then applies it to `cache` when there is one.
///
/// Every consumer of the lifecycle lane goes through here, so no consumer can
/// skip a step (#658).
pub async fn on_lifecycle(
    cache: Option<&tokio::sync::Mutex<NotificationCache>>,
    server_id: &ServerId,
    pinned_tsserver: Option<&std::path::Path>,
    notif: crate::lsp::LspNotification,
) {
    match cache {
        Some(cache) => {
            on_lifecycle_locked(&mut *cache.lock().await, server_id, pinned_tsserver, notif);
        }
        None => warn_if_pin_ignored(pinned_tsserver, &notif, server_id),
    }
}

/// The synchronous part of [`on_lifecycle`], for a caller that already holds
/// the cache.
pub fn on_lifecycle_locked(
    cache: &mut NotificationCache,
    server_id: &ServerId,
    pinned_tsserver: Option<&std::path::Path>,
    notif: crate::lsp::LspNotification,
) {
    warn_if_pin_ignored(pinned_tsserver, &notif, server_id);
    apply_lifecycle_notification(cache, server_id, notif);
}

#[cfg(test)]
mod pull_tests;

#[cfg(test)]
mod tests {
    use lsp_types::{Position, Range};

    use super::bounds::*;
    use super::*;
    use crate::bridge::indexing::IndexingReset;
    use crate::test_lsp::CapturedLogs;

    /// Every test in this module that doesn't exercise multi-server
    /// fairness routes through one implicit server, so `set_diagnostics_route_count`
    /// is left at its default of `1` (full `MAX_DIAGNOSTIC_ENTRIES` budget).
    fn test_server() -> ServerId {
        ServerId::from_static("test-server")
    }

    #[test]
    fn a_chatty_server_evicts_only_its_own_entries_and_the_merge_keeps_arrival_order() {
        let (chatty, quiet) = (test_server(), ServerId::from_static("python"));
        let mut cache = NotificationCache::new();
        cache.store_log(&quiet, LogLevel::Info, "first".to_owned());
        for i in 0..MAX_LOG_ENTRIES * 2 {
            cache.store_log(&chatty, LogLevel::Info, format!("chatty {i}"));
        }
        cache.store_log(&quiet, LogLevel::Info, "last".to_owned());

        let all = cache.logs(None);
        let quiet_only: Vec<_> = cache
            .logs(Some(&quiet))
            .into_iter()
            .map(|entry| (entry.server.clone(), entry.message.as_str()))
            .collect();

        assert_eq!(all.len(), MAX_LOG_ENTRIES + 2);
        assert_eq!(all[0].message, "first");
        assert_eq!(all[1].message, format!("chatty {MAX_LOG_ENTRIES}"));
        assert_eq!(all[all.len() - 1].message, "last");
        assert_eq!(
            quiet_only,
            [(quiet.clone(), "first"), (quiet.clone(), "last")]
        );
    }

    #[test]
    fn test_notification_cache_new() {
        let cache = NotificationCache::new();
        assert_eq!(cache.diagnostics_count(), 0);
        assert_eq!(cache.logs_count(), 0);
        assert_eq!(cache.messages_count(), 0);
    }

    #[test]
    fn test_store_and_diagnostics() {
        let mut cache = NotificationCache::new();
        let uri: Uri = Uri::from("file:///test.rs");

        let diagnostic = LspDiagnostic {
            range: Range {
                start: Position {
                    line: 0,
                    character: 0,
                },
                end: Position {
                    line: 0,
                    character: 5,
                },
            },
            severity: Some(lsp_types::DiagnosticSeverity::Error),
            message: "test error".to_string().into(),
            code: None,
            source: None,
            code_description: None,
            related_information: None,
            tags: None,
            data: None,
        };

        cache.store_diagnostics(&test_server(), &uri, Some(1), vec![diagnostic]);

        let stored = cache.diagnostics(&uri).unwrap();
        assert_eq!(stored.uri, uri);
        assert_eq!(stored.version.map(DocumentVersion::get), Some(1));
        assert_eq!(stored.diagnostics.len(), 1);
        assert_eq!(
            stored.diagnostics[0].message,
            lsp_types::Message::String("test error".to_string())
        );
    }

    /// #311: a single diagnostic's `message` must be bounded independently
    /// of `MAX_DIAGNOSTIC_ENTRIES`, which only caps the number of entries.
    #[test]
    fn test_store_diagnostics_truncates_oversized_message() {
        let mut cache = NotificationCache::new();
        let uri: Uri = Uri::from("file:///test.rs");
        let oversized = "a".repeat(MAX_ENTRY_TEXT_BYTES + 100);

        let diagnostic = LspDiagnostic {
            range: Range {
                start: Position {
                    line: 0,
                    character: 0,
                },
                end: Position {
                    line: 0,
                    character: 5,
                },
            },
            severity: Some(lsp_types::DiagnosticSeverity::Error),
            message: oversized.clone().into(),
            code: None,
            source: None,
            code_description: None,
            related_information: None,
            tags: None,
            data: None,
        };

        cache.store_diagnostics(&test_server(), &uri, Some(1), vec![diagnostic]);

        let stored = cache.diagnostics(&uri).unwrap();
        let stored = message_as_str(&stored.diagnostics[0].message);
        assert!(stored.len() < oversized.len());
        assert!(stored.ends_with("... (truncated)"));
    }

    /// Minimal diagnostic with an arbitrary `message`, for tests that only
    /// care about size/count bounds rather than range/severity details.
    fn minimal_diagnostic(message: String) -> LspDiagnostic {
        LspDiagnostic {
            range: Range {
                start: Position {
                    line: 0,
                    character: 0,
                },
                end: Position {
                    line: 0,
                    character: 5,
                },
            },
            severity: Some(lsp_types::DiagnosticSeverity::Error),
            message: message.into(),
            code: None,
            source: None,
            code_description: None,
            related_information: None,
            tags: None,
            data: None,
        }
    }

    /// #693: one severity order serves the report and the size cap, and a
    /// diagnostic without a severity counts as information in both.
    #[test]
    fn test_reported_severity_orders_most_severe_first_and_defaults_to_information() {
        let mut severityless = minimal_diagnostic("none".to_string());
        severityless.severity = None;
        let mut hint = minimal_diagnostic("hint".to_string());
        hint.severity = Some(lsp_types::DiagnosticSeverity::Hint);

        assert_eq!(
            ReportedSeverity::of(&severityless),
            ReportedSeverity::Information
        );
        assert!(ReportedSeverity::of(&severityless) < ReportedSeverity::of(&hint));
        assert!(ReportedSeverity::Error < ReportedSeverity::Warning);
        assert!(ReportedSeverity::Warning < ReportedSeverity::Information);
    }

    /// #311 C1: `MAX_ENTRY_TEXT_BYTES` alone bounds one `message` field, not
    /// the whole entry -- many diagnostics, each individually small, must
    /// still be capped in aggregate.
    #[test]
    fn test_store_diagnostics_caps_aggregate_size_for_many_small_diagnostics() {
        let mut cache = NotificationCache::new();
        let uri: Uri = Uri::from("file:///test.rs");

        // Each diagnostic is far under MAX_ENTRY_TEXT_BYTES individually,
        // but 5000 of them comfortably exceeds MAX_DIAGNOSTICS_ENTRY_BYTES
        // in aggregate.
        let diagnostics: Vec<LspDiagnostic> = (0..5000)
            .map(|i| {
                minimal_diagnostic(format!(
                    "diagnostic number {i}, padded: {}",
                    "x".repeat(200)
                ))
            })
            .collect();
        let original_count = diagnostics.len();

        cache.store_diagnostics(&test_server(), &uri, Some(1), diagnostics);

        let stored = &cache.diagnostics(&uri).unwrap().diagnostics;
        assert!(
            stored.len() < original_count,
            "aggregate cap must trim the list, kept {} of {original_count}",
            stored.len()
        );
        assert!(!stored.is_empty(), "must keep at least one diagnostic");
        let serialized_len = serde_json::to_vec(stored).unwrap().len();
        assert!(
            serialized_len <= MAX_DIAGNOSTICS_ENTRY_BYTES,
            "stored entry must fit the aggregate cap, got {serialized_len} bytes"
        );
    }

    /// #311 S6: a naive flat halve would keep only the first N/2
    /// diagnostics even when far more than that would actually fit --
    /// truncation must find the largest prefix that fits instead.
    #[test]
    fn test_store_diagnostics_truncation_keeps_largest_fitting_prefix() {
        let mut cache = NotificationCache::new();
        let uri: Uri = Uri::from("file:///test.rs");

        // Each diagnostic serializes to roughly 300 bytes; ~3800 of them
        // fit under the 1 MiB cap, well over half of the 5000 published --
        // a flat halve would incorrectly stop at 2500.
        let diagnostics: Vec<LspDiagnostic> = (0..5000)
            .map(|i| minimal_diagnostic(format!("diagnostic {i}: {}", "x".repeat(250))))
            .collect();

        cache.store_diagnostics(&test_server(), &uri, Some(1), diagnostics);

        let stored = &cache.diagnostics(&uri).unwrap().diagnostics;
        assert!(
            stored.len() > 2600,
            "largest-fitting-prefix search must keep far more than half, kept {}",
            stored.len()
        );
        let serialized_len = serde_json::to_vec(stored).unwrap().len();
        assert!(serialized_len <= MAX_DIAGNOSTICS_ENTRY_BYTES);
        // The search must find the *largest* fitting prefix, not just *a*
        // fitting one: one more diagnostic than what was kept must no
        // longer fit (otherwise it should have been kept too).
        let mut with_one_more = stored.clone();
        with_one_more.push(minimal_diagnostic(format!(
            "diagnostic overflow: {}",
            "x".repeat(250)
        )));
        assert!(
            serde_json::to_vec(&with_one_more).unwrap().len() > MAX_DIAGNOSTICS_ENTRY_BYTES,
            "kept count must be the largest that fits, not merely a fitting count"
        );
    }

    /// #311 S6: truncation must prefer keeping higher-severity diagnostics,
    /// not just whichever the server happened to publish first -- a late
    /// `ERROR` must survive over leading `HINT`-level noise.
    #[test]
    fn test_store_diagnostics_truncation_prefers_higher_severity() {
        let mut cache = NotificationCache::new();
        let uri: Uri = Uri::from("file:///test.rs");

        let mut diagnostics: Vec<LspDiagnostic> = (0..5000)
            .map(|i| {
                let mut d = minimal_diagnostic(format!("hint {i}: {}", "x".repeat(200)));
                d.severity = Some(lsp_types::DiagnosticSeverity::Hint);
                d
            })
            .collect();
        let mut trailing_error = minimal_diagnostic("the one real error".to_string());
        trailing_error.severity = Some(lsp_types::DiagnosticSeverity::Error);
        diagnostics.push(trailing_error);

        cache.store_diagnostics(&test_server(), &uri, Some(1), diagnostics);

        let stored = &cache.diagnostics(&uri).unwrap().diagnostics;
        assert!(
            stored
                .iter()
                .any(|d| message_as_str(&d.message) == "the one real error"),
            "the trailing ERROR diagnostic must survive truncation over leading HINT noise"
        );
    }

    /// #311 S7 / M7: truncating the diagnostics list must not be silent --
    /// a caller with no visibility into this cache would otherwise have no
    /// way to know a `get_cached_diagnostics` result is incomplete.
    #[test]
    fn test_store_diagnostics_warns_when_truncating_list() {
        use tracing_subscriber::layer::SubscriberExt as _;

        let mut cache = NotificationCache::new();
        let uri: Uri = Uri::from("file:///test.rs");
        let diagnostics: Vec<LspDiagnostic> = (0..5000)
            .map(|i| minimal_diagnostic(format!("diagnostic {i}: {}", "x".repeat(250))))
            .collect();

        let captured = CapturedLogs::default();
        let subscriber = tracing_subscriber::registry().with(captured.clone());
        let guard = tracing::subscriber::set_default(subscriber);
        cache.store_diagnostics(&test_server(), &uri, Some(1), diagnostics);
        drop(guard);

        let events = captured.events();
        assert!(
            events.iter().any(|event| {
                event.message.contains("highest-severity") && event.has_field("uri=file:///test.rs")
            }),
            "expected a truncation warning naming the URI, got: {events:?}"
        );
    }

    /// #311 S7: dropping a diagnostic's `data` breaks the LSP contract that
    /// it round-trips to a later `textDocument/codeAction` request -- this
    /// must be logged, not silent.
    #[test]
    fn test_store_diagnostics_warns_when_dropping_data_blob() {
        use tracing_subscriber::layer::SubscriberExt as _;

        let mut cache = NotificationCache::new();
        let uri: Uri = Uri::from("file:///test.rs");
        let mut diagnostic = minimal_diagnostic("small message".to_string());
        diagnostic.data = Some(serde_json::json!({
            "blob": "x".repeat(MAX_DIAGNOSTICS_ENTRY_BYTES + 1000),
        }));

        let captured = CapturedLogs::default();
        let subscriber = tracing_subscriber::registry().with(captured.clone());
        let guard = tracing::subscriber::set_default(subscriber);
        cache.store_diagnostics(&test_server(), &uri, Some(1), vec![diagnostic]);
        drop(guard);

        let events = captured.events();
        assert!(
            events.iter().any(|event| {
                event.message.contains("dropped its data")
                    && event.has_field("quick_fix_may_not_resolve=true")
            }),
            "expected a warning noting the code-action quick-fix impact, got: {events:?}"
        );
    }

    /// #311 C1: a single diagnostic dominated by an oversized `data` blob
    /// must be capped even though `message` alone is small -- the aggregate
    /// list-halving path can't shrink a one-element list, so the opaque
    /// fields on that single diagnostic must be dropped instead.
    #[test]
    fn test_store_diagnostics_drops_oversized_data_blob_on_single_diagnostic() {
        let mut cache = NotificationCache::new();
        let uri: Uri = Uri::from("file:///test.rs");

        let mut diagnostic = minimal_diagnostic("small message".to_string());
        diagnostic.data = Some(serde_json::json!({
            "blob": "x".repeat(MAX_DIAGNOSTICS_ENTRY_BYTES + 1000),
        }));

        cache.store_diagnostics(&test_server(), &uri, Some(1), vec![diagnostic]);

        let stored = &cache.diagnostics(&uri).unwrap().diagnostics;
        assert_eq!(stored.len(), 1);
        assert_eq!(
            stored[0].message,
            lsp_types::Message::String("small message".to_string())
        );
        assert!(
            stored[0].data.is_none(),
            "oversized data blob must be dropped"
        );
        let serialized_len = serde_json::to_vec(stored).unwrap().len();
        assert!(
            serialized_len <= MAX_DIAGNOSTICS_ENTRY_BYTES,
            "stored entry must fit the aggregate cap after dropping data, got {serialized_len} bytes"
        );
    }

    /// #311 C1 follow-up: an oversized `source` (not `data`) on a single
    /// diagnostic must also be brought back under the cap -- the
    /// opaque-field-drop mitigation alone does not touch `source`, which is
    /// a plain string and must be truncated instead.
    #[test]
    fn test_store_diagnostics_truncates_oversized_source_on_single_diagnostic() {
        let mut cache = NotificationCache::new();
        let uri: Uri = Uri::from("file:///test.rs");

        let mut diagnostic = minimal_diagnostic("small message".to_string());
        diagnostic.source = Some("x".repeat(MAX_DIAGNOSTICS_ENTRY_BYTES + 1000));

        cache.store_diagnostics(&test_server(), &uri, Some(1), vec![diagnostic]);

        let stored = &cache.diagnostics(&uri).unwrap().diagnostics;
        assert_eq!(stored.len(), 1);
        assert_eq!(
            stored[0].message,
            lsp_types::Message::String("small message".to_string())
        );
        let serialized_len = serde_json::to_vec(stored).unwrap().len();
        assert!(
            serialized_len <= MAX_DIAGNOSTICS_ENTRY_BYTES,
            "stored entry must fit the aggregate cap after truncating source, got {serialized_len} bytes"
        );
    }

    /// #311 C1 follow-up: `cap_diagnostics_entry_size`'s postcondition --
    /// the result always fits `MAX_DIAGNOSTICS_ENTRY_BYTES` -- must hold
    /// even when every uncapped field is maxed out simultaneously, not just
    /// one at a time. This is the terminal-enforcement guarantee itself,
    /// exercised end to end through `store_diagnostics` rather than by
    /// calling the private function directly.
    #[test]
    fn test_store_diagnostics_caps_single_diagnostic_with_every_field_maxed_out() {
        let mut cache = NotificationCache::new();
        let uri: Uri = Uri::from("file:///test.rs");

        // Each field individually exceeds MAX_ENTRY_TEXT_BYTES (so
        // source/code truncation is exercised) and the combination exceeds
        // MAX_DIAGNOSTICS_ENTRY_BYTES, without needing to allocate multiple
        // megabytes per field just to prove the same point.
        let mut diagnostic = minimal_diagnostic("x".repeat(MAX_ENTRY_TEXT_BYTES + 1000));
        diagnostic.source = Some("x".repeat(MAX_ENTRY_TEXT_BYTES + 1000));
        diagnostic.code = Some(lsp_types::Code::String(
            "x".repeat(MAX_ENTRY_TEXT_BYTES + 1000),
        ));
        diagnostic.data = Some(serde_json::json!({ "blob": "x".repeat(MAX_ENTRY_TEXT_BYTES) }));
        diagnostic.tags = Some(vec![lsp_types::DiagnosticTag::Unnecessary; 50]);
        diagnostic.related_information = Some(vec![
            lsp_types::DiagnosticRelatedInformation {
                location: lsp_types::Location {
                    uri: uri.clone(),
                    range: Range::default(),
                },
                message: "x".repeat(1000),
            };
            5
        ]);

        cache.store_diagnostics(&test_server(), &uri, Some(1), vec![diagnostic]);

        let stored = &cache.diagnostics(&uri).unwrap().diagnostics;
        assert_eq!(stored.len(), 1);
        let serialized_len = serde_json::to_vec(stored).unwrap().len();
        assert!(
            serialized_len <= MAX_DIAGNOSTICS_ENTRY_BYTES,
            "postcondition must hold even with every field maxed out, got {serialized_len} bytes"
        );
    }

    /// #311 C1 follow-up: exercises `cap_diagnostics_entry_size`'s terminal
    /// fallback directly. `message` is the one field the field-specific
    /// mitigations never touch (they only cover
    /// `source`/`code`/`data`/`code_description`/`related_information`/
    /// `tags`), so an oversized, *untruncated* message -- as it would be if
    /// this private function were ever called without `store_diagnostics`'s
    /// own prior message truncation -- must still be brought under budget
    /// by the terminal step, not left to slip through.
    #[test]
    fn test_cap_diagnostics_entry_size_terminal_fallback_bounds_untruncated_message() {
        let uri: Uri = Uri::from("file:///test.rs");
        let mut diagnostics = vec![minimal_diagnostic(
            "x".repeat(MAX_DIAGNOSTICS_ENTRY_BYTES + 1000),
        )];

        cap_diagnostics_entry_size(&uri, &mut diagnostics);

        assert_eq!(diagnostics.len(), 1);
        assert!(
            message_as_str(&diagnostics[0].message).len()
                <= DIAGNOSTIC_TERMINAL_FALLBACK_MESSAGE_BYTES + 20,
            "terminal fallback must truncate the message itself, got {} bytes",
            message_as_str(&diagnostics[0].message).len()
        );
        let serialized_len = serde_json::to_vec(&diagnostics).unwrap().len();
        assert!(
            serialized_len <= MAX_DIAGNOSTICS_ENTRY_BYTES,
            "postcondition must hold via the terminal fallback, got {serialized_len} bytes"
        );
    }

    fn serialized_len_of(diagnostics: &[LspDiagnostic]) -> usize {
        serde_json::to_vec(diagnostics).unwrap().len()
    }

    /// #743 (a): a list the cheap estimate admits is sized by the estimate,
    /// an upper bound of the real size.
    #[test]
    fn test_cap_size_of_an_estimable_list_is_the_estimate() {
        let uri: Uri = Uri::from("file:///test.rs");
        let mut diagnostics = vec![minimal_diagnostic("short".to_owned()); 3];

        let size = cap_diagnostics_entry_size(&uri, &mut diagnostics);

        assert_eq!(diagnostics.len(), 3);
        assert!(size >= serialized_len_of(&diagnostics), "{size}");
        assert!(size <= MAX_DIAGNOSTICS_ENTRY_BYTES);
    }

    /// #743 (b): a list that needs real serialization and fits is sized by
    /// that one measurement.
    #[test]
    fn test_cap_size_of_a_fitting_list_with_data_is_its_serialized_length() {
        let uri: Uri = Uri::from("file:///test.rs");
        let mut diagnostics: Vec<LspDiagnostic> = (0..50)
            .map(|n| {
                let mut diagnostic = minimal_diagnostic(format!("d{n}"));
                diagnostic.data = Some(serde_json::json!({ "n": n }));
                diagnostic
            })
            .collect();

        let size = cap_diagnostics_entry_size(&uri, &mut diagnostics);

        assert_eq!(diagnostics.len(), 50);
        assert_eq!(size, serialized_len_of(&diagnostics));
    }

    /// #743 (c): after the list is cut to a fitting prefix the size is that of
    /// the final list, not of a measurement taken during the search.
    #[test]
    fn test_cap_size_after_cutting_the_list_is_the_final_serialized_length() {
        let uri: Uri = Uri::from("file:///test.rs");
        let blob = "x".repeat(MAX_ENTRY_TEXT_BYTES / 2);
        let mut diagnostics: Vec<LspDiagnostic> = (0..8)
            .map(|n| {
                let mut diagnostic = minimal_diagnostic(format!("d{n}"));
                diagnostic.data = Some(serde_json::json!({ "blob": blob }));
                diagnostic
            })
            .collect();

        let size = cap_diagnostics_entry_size(&uri, &mut diagnostics);

        assert!(diagnostics.len() < 8);
        assert_eq!(size, serialized_len_of(&diagnostics));
        assert!(size <= MAX_DIAGNOSTICS_ENTRY_BYTES);
    }

    /// #743 (c): a single diagnostic whose opaque fields are dropped is sized
    /// after the drop.
    #[test]
    fn test_cap_size_after_dropping_opaque_fields_is_the_final_serialized_length() {
        let uri: Uri = Uri::from("file:///test.rs");
        let mut diagnostic = minimal_diagnostic("only".to_owned());
        diagnostic.data =
            Some(serde_json::json!({ "blob": "x".repeat(MAX_DIAGNOSTICS_ENTRY_BYTES) }));
        let mut diagnostics = vec![diagnostic];

        let size = cap_diagnostics_entry_size(&uri, &mut diagnostics);

        assert!(diagnostics[0].data.is_none());
        assert_eq!(size, serialized_len_of(&diagnostics));
    }

    /// #743 (c): the terminal fallback sizes the list it leaves behind.
    #[test]
    fn test_cap_size_after_the_terminal_fallback_is_the_final_serialized_length() {
        let uri: Uri = Uri::from("file:///test.rs");
        let mut diagnostics = vec![minimal_diagnostic(
            "x".repeat(MAX_DIAGNOSTICS_ENTRY_BYTES + 1000),
        )];

        let size = cap_diagnostics_entry_size(&uri, &mut diagnostics);

        assert_eq!(size, serialized_len_of(&diagnostics));
        assert!(size <= MAX_DIAGNOSTICS_ENTRY_BYTES);
    }

    /// #743: the size a `BoundedDiagnostics` records is the one the cap
    /// function measured, for a list that needs real serialization.
    #[test]
    fn test_bounded_diagnostics_records_the_size_it_measured() {
        let uri: Uri = Uri::from("file:///test.rs");
        let diagnostics: Vec<LspDiagnostic> = (0..1000)
            .map(|n| {
                let mut diagnostic = minimal_diagnostic(format!("d{n}"));
                diagnostic.data = Some(serde_json::json!({ "n": n }));
                diagnostic
            })
            .collect();

        let bounded = BoundedDiagnostics::new(&uri, diagnostics);

        assert_eq!(
            bounded.buffered_bytes(),
            serialized_len_of(bounded.as_slice())
        );
    }

    /// #311 S5: when no diagnostic carries `data`/`code_description`/
    /// `related_information`/`tags` and the cheap size estimate is already
    /// under budget, nothing should be modified -- the fast path must not
    /// alter content it didn't need to touch.
    #[test]
    fn test_store_diagnostics_cheap_path_leaves_small_diagnostics_untouched() {
        let mut cache = NotificationCache::new();
        let uri: Uri = Uri::from("file:///test.rs");

        let mut diagnostic = minimal_diagnostic("a small, ordinary diagnostic message".to_string());
        diagnostic.source = Some("rustc".to_string());

        cache.store_diagnostics(&test_server(), &uri, Some(1), vec![diagnostic]);

        let stored = &cache.diagnostics(&uri).unwrap().diagnostics;
        assert_eq!(stored.len(), 1);
        assert_eq!(
            stored[0].message,
            lsp_types::Message::String("a small, ordinary diagnostic message".to_string())
        );
        assert_eq!(stored[0].source.as_deref(), Some("rustc"));
    }

    /// #311 S5 follow-up: the critic's exact counterexample. A NUL-heavy
    /// message's *raw* byte length looks small enough for the cheap
    /// estimate to skip the real check, but its *serialized* (JSON-escaped)
    /// size is up to `JSON_ESCAPE_WORST_CASE_FACTOR`x larger -- each NUL
    /// byte costs 6 bytes as `\u0000` once JSON-encoded. Three diagnostics
    /// at exactly `MAX_ENTRY_TEXT_BYTES` of NULs each previously passed the
    /// old raw-length estimate (787,200 bytes, under the 1 MiB cap) while
    /// actually serializing to roughly 4.5 MiB -- letting an entry ~4.5x
    /// over budget skip `fits`/truncation/terminal-fallback entirely.
    #[test]
    fn test_store_diagnostics_cheap_path_escape_safe_for_control_character_heavy_message() {
        let mut cache = NotificationCache::new();
        let uri: Uri = Uri::from("file:///test.rs");

        let nul_heavy_message = "\0".repeat(MAX_ENTRY_TEXT_BYTES);
        let diagnostics: Vec<LspDiagnostic> = (0..3)
            .map(|_| minimal_diagnostic(nul_heavy_message.clone()))
            .collect();

        cache.store_diagnostics(&test_server(), &uri, Some(1), diagnostics);

        let stored = &cache.diagnostics(&uri).unwrap().diagnostics;
        let serialized_len = serde_json::to_vec(stored).unwrap().len();
        assert!(
            serialized_len <= MAX_DIAGNOSTICS_ENTRY_BYTES,
            "escape-heavy content must not let the cheap-estimate fast path skip the real cap, \
             got {serialized_len} bytes"
        );
    }

    #[test]
    fn test_store_diagnostics_replaces_existing() {
        let mut cache = NotificationCache::new();
        let uri: Uri = Uri::from("file:///test.rs");

        cache.store_diagnostics(&test_server(), &uri, Some(1), vec![]);
        assert_eq!(cache.diagnostics_count(), 1);

        cache.store_diagnostics(&test_server(), &uri, Some(2), vec![]);
        assert_eq!(cache.diagnostics_count(), 1);

        let stored = cache.diagnostics(&uri).unwrap();
        assert_eq!(stored.version.map(DocumentVersion::get), Some(2));
    }

    #[test]
    fn test_forget_file_removes_pushed_and_pulled_entries_of_one_file() {
        let mut cache = NotificationCache::new();
        let gone = Uri::from("file:///gone.rs");
        let kept = Uri::from("file:///kept.rs");
        for uri in [&gone, &kept] {
            cache.store_published_diagnostics(
                &test_server(),
                &PublishedDiagnosticsUri::for_test(uri.clone(), uri.clone()),
                None,
                Vec::new(),
            );
        }
        cache.store_pulled_for_test(&test_server(), &gone, Vec::new());

        assert!(cache.forget_file(&gone));

        assert!(!cache.has_diagnostics(&gone));
        assert!(cache.has_diagnostics(&kept));
        assert!(!cache.forget_file(&gone));
        cache.assert_consistent();
    }

    #[test]
    fn test_log_timestamp_round_trips_as_rfc3339() {
        let mut cache = NotificationCache::new();
        cache.store_log(&test_server(), LogLevel::Info, "x".to_string());
        let entry = &cache.logs(None)[0];

        let json = serde_json::to_value(entry).unwrap();
        let text = json["timestamp"].as_str().unwrap();
        assert!(text.ends_with('Z'), "{text}");
        let back: LogEntry = serde_json::from_value(json).unwrap();
        assert_eq!(back.timestamp, entry.timestamp);
    }

    #[test]
    fn test_store_and_get_logs() {
        let mut cache = NotificationCache::new();

        cache.store_log(&test_server(), LogLevel::Error, "error message".to_string());
        cache.store_log(&test_server(), LogLevel::Info, "info message".to_string());

        let logs = cache.logs(None);
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0].level, LogLevel::Error);
        assert_eq!(logs[0].message, "error message");
        assert_eq!(logs[1].level, LogLevel::Info);
        assert_eq!(logs[1].message, "info message");
    }

    #[test]
    fn test_logs_max_capacity() {
        let mut cache = NotificationCache::new();

        // Add more than MAX_LOG_ENTRIES
        for i in 0..MAX_LOG_ENTRIES + 10 {
            cache.store_log(&test_server(), LogLevel::Info, format!("message {i}"));
        }

        assert_eq!(cache.logs_count(), MAX_LOG_ENTRIES);

        // Oldest entries should be removed (FIFO)
        let logs = cache.logs(None);
        assert_eq!(logs.first().unwrap().message, "message 10");
        assert_eq!(
            logs.last().unwrap().message,
            format!("message {}", MAX_LOG_ENTRIES + 9)
        );
    }

    /// #311: `MAX_LOG_ENTRIES` bounds the number of log entries, but not the
    /// size of any one entry -- an oversized message must be truncated
    /// rather than stored verbatim.
    #[test]
    fn test_store_log_truncates_oversized_message() {
        let mut cache = NotificationCache::new();
        let oversized = "a".repeat(MAX_ENTRY_TEXT_BYTES + 100);

        cache.store_log(&test_server(), LogLevel::Info, oversized.clone());

        let stored = &cache.logs(None)[0].message;
        assert!(stored.len() < oversized.len());
        assert!(stored.ends_with("... (truncated)"));
    }

    #[test]
    fn test_store_log_does_not_truncate_message_at_or_below_limit() {
        let mut cache = NotificationCache::new();
        let message = "a".repeat(MAX_ENTRY_TEXT_BYTES);

        cache.store_log(&test_server(), LogLevel::Info, message.clone());

        assert_eq!(cache.logs(None)[0].message, message);
    }

    #[test]
    fn test_store_and_get_messages() {
        let mut cache = NotificationCache::new();

        cache.store_message(&test_server(), LogLevel::Error, "error msg".to_string());
        cache.store_message(&test_server(), LogLevel::Warning, "warning msg".to_string());

        let messages = cache.messages(None);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].message_type, LogLevel::Error);
        assert_eq!(messages[0].message, "error msg");
        assert_eq!(messages[1].message_type, LogLevel::Warning);
        assert_eq!(messages[1].message, "warning msg");
    }

    #[test]
    fn test_messages_max_capacity() {
        let mut cache = NotificationCache::new();

        // Add more than MAX_SERVER_MESSAGES
        for i in 0..MAX_SERVER_MESSAGES + 10 {
            cache.store_message(&test_server(), LogLevel::Info, format!("message {i}"));
        }

        assert_eq!(cache.messages_count(), MAX_SERVER_MESSAGES);

        // Oldest entries should be removed (FIFO)
        let messages = cache.messages(None);
        assert_eq!(messages.first().unwrap().message, "message 10");
        assert_eq!(
            messages.last().unwrap().message,
            format!("message {}", MAX_SERVER_MESSAGES + 9)
        );
    }

    /// #311: same per-entry byte cap as `store_log`, applied to server messages.
    #[test]
    fn test_store_message_truncates_oversized_message() {
        let mut cache = NotificationCache::new();
        let oversized = "a".repeat(MAX_ENTRY_TEXT_BYTES + 100);

        cache.store_message(&test_server(), LogLevel::Info, oversized.clone());

        let stored = &cache.messages(None)[0].message;
        assert!(stored.len() < oversized.len());
        assert!(stored.ends_with("... (truncated)"));
    }

    #[test]
    fn test_log_levels() {
        let mut cache = NotificationCache::new();

        cache.store_log(&test_server(), LogLevel::Error, "error".to_string());
        cache.store_log(&test_server(), LogLevel::Warning, "warning".to_string());
        cache.store_log(&test_server(), LogLevel::Info, "info".to_string());
        cache.store_log(&test_server(), LogLevel::Debug, "debug".to_string());

        let logs = cache.logs(None);
        assert_eq!(logs[0].level, LogLevel::Error);
        assert_eq!(logs[1].level, LogLevel::Warning);
        assert_eq!(logs[2].level, LogLevel::Info);
        assert_eq!(logs[3].level, LogLevel::Debug);
    }

    #[test]
    fn test_message_types() {
        let mut cache = NotificationCache::new();

        cache.store_message(&test_server(), LogLevel::Error, "error".to_string());
        cache.store_message(&test_server(), LogLevel::Warning, "warning".to_string());
        cache.store_message(&test_server(), LogLevel::Info, "info".to_string());
        cache.store_message(&test_server(), LogLevel::Log, "log".to_string());

        let messages = cache.messages(None);
        assert_eq!(messages[0].message_type, LogLevel::Error);
        assert_eq!(messages[1].message_type, LogLevel::Warning);
        assert_eq!(messages[2].message_type, LogLevel::Info);
        assert_eq!(messages[3].message_type, LogLevel::Log);
    }

    #[test]
    fn test_log_level_from_lsp_message_type() {
        use lsp_types::MessageType as Lsp;
        assert_eq!(LogLevel::from(Lsp::Error), LogLevel::Error);
        assert_eq!(LogLevel::from(Lsp::Warning), LogLevel::Warning);
        assert_eq!(LogLevel::from(Lsp::Info), LogLevel::Info);
        assert_eq!(LogLevel::from(Lsp::Log), LogLevel::Log);
        assert_eq!(LogLevel::from(Lsp::Debug), LogLevel::Debug);
        assert_eq!(LogLevel::from(Lsp::Custom(99)), LogLevel::Debug);
    }

    #[test]
    fn test_log_level_meets_ordering() {
        let ordered = [
            LogLevel::Error,
            LogLevel::Warning,
            LogLevel::Info,
            LogLevel::Log,
            LogLevel::Debug,
        ];
        for (i, level) in ordered.iter().enumerate() {
            for (j, min) in ordered.iter().enumerate() {
                assert_eq!(level.meets(*min), i <= j, "{level:?} vs {min:?}");
            }
        }
    }

    #[test]
    fn test_log_entry_and_server_message_serialize_levels_lowercase() {
        let mut cache = NotificationCache::new();
        cache.store_log(&test_server(), LogLevel::Log, "l".to_string());
        cache.store_message(&test_server(), LogLevel::Debug, "m".to_string());

        let entry = serde_json::to_value(cache.logs(None)[0]).unwrap();
        assert_eq!(entry["level"], "log");
        let message = serde_json::to_value(cache.messages(None)[0]).unwrap();
        assert_eq!(message["message_type"], "debug");
    }

    #[test]
    fn test_log_level_serializes_lowercase() {
        assert_eq!(serde_json::to_string(&LogLevel::Log).unwrap(), "\"log\"");
        assert_eq!(
            serde_json::from_str::<LogLevel>("\"debug\"").unwrap(),
            LogLevel::Debug
        );
    }

    #[test]
    fn test_timestamp_ordering() {
        let mut cache = NotificationCache::new();

        cache.store_log(&test_server(), LogLevel::Info, "first".to_string());
        std::thread::sleep(std::time::Duration::from_millis(10));
        cache.store_log(&test_server(), LogLevel::Info, "second".to_string());

        let logs = cache.logs(None);
        assert!(logs[0].timestamp < logs[1].timestamp);
    }

    #[test]
    fn test_store_diagnostics_empty_list() {
        let mut cache = NotificationCache::new();
        let uri: Uri = Uri::from("file:///test.rs");

        let diagnostic = LspDiagnostic {
            range: Range {
                start: Position {
                    line: 0,
                    character: 0,
                },
                end: Position {
                    line: 0,
                    character: 5,
                },
            },
            severity: Some(lsp_types::DiagnosticSeverity::Error),
            message: "test error".to_string().into(),
            code: None,
            source: None,
            code_description: None,
            related_information: None,
            tags: None,
            data: None,
        };

        cache.store_diagnostics(&test_server(), &uri, Some(1), vec![diagnostic]);
        assert_eq!(cache.diagnostics(&uri).unwrap().diagnostics.len(), 1);

        cache.store_diagnostics(&test_server(), &uri, Some(2), vec![]);
        let stored = cache.diagnostics(&uri).unwrap();
        assert_eq!(stored.diagnostics.len(), 0);
        assert_eq!(stored.version.map(DocumentVersion::get), Some(2));
    }

    #[test]
    fn test_store_many_diagnostics_single_file() {
        let mut cache = NotificationCache::new();
        let uri: Uri = Uri::from("file:///test.rs");

        let diagnostics: Vec<LspDiagnostic> = (0..100)
            .map(|i| LspDiagnostic {
                range: Range {
                    start: Position {
                        line: i,
                        character: 0,
                    },
                    end: Position {
                        line: i,
                        character: 10,
                    },
                },
                message: format!("Error {i}").into(),
                severity: Some(lsp_types::DiagnosticSeverity::Error),
                code: None,
                source: None,
                code_description: None,
                related_information: None,
                tags: None,
                data: None,
            })
            .collect();

        cache.store_diagnostics(&test_server(), &uri, Some(1), diagnostics);

        let stored = cache.diagnostics(&uri).unwrap();
        assert_eq!(stored.diagnostics.len(), 100);
    }

    #[test]
    fn test_logs_exact_capacity_boundary() {
        let mut cache = NotificationCache::new();

        for i in 0..MAX_LOG_ENTRIES {
            cache.store_log(&test_server(), LogLevel::Info, format!("message {i}"));
        }
        assert_eq!(cache.logs_count(), MAX_LOG_ENTRIES);

        cache.store_log(&test_server(), LogLevel::Info, "overflow".to_string());
        assert_eq!(cache.logs_count(), MAX_LOG_ENTRIES);
        assert_eq!(cache.logs(None).first().unwrap().message, "message 1");
    }

    #[test]
    fn test_messages_exact_capacity_boundary() {
        let mut cache = NotificationCache::new();

        for i in 0..MAX_SERVER_MESSAGES {
            cache.store_message(&test_server(), LogLevel::Info, format!("message {i}"));
        }
        assert_eq!(cache.messages_count(), MAX_SERVER_MESSAGES);

        cache.store_message(&test_server(), LogLevel::Info, "overflow".to_string());
        assert_eq!(cache.messages_count(), MAX_SERVER_MESSAGES);
        assert_eq!(cache.messages(None).first().unwrap().message, "message 1");
    }

    #[test]
    fn test_diagnostics_max_capacity() {
        let mut cache = NotificationCache::new();

        for i in 0..MAX_DIAGNOSTIC_ENTRIES + 10 {
            let uri: Uri = Uri::from(format!("file:///test{i}.rs"));
            cache.store_diagnostics(&test_server(), &uri, Some(1), vec![]);
        }

        assert_eq!(cache.diagnostics_count(), MAX_DIAGNOSTIC_ENTRIES);

        // Oldest entries should be evicted (FIFO).
        let evicted: Uri = Uri::from("file:///test0.rs");
        assert!(cache.diagnostics(&evicted).is_none());
        let newest: Uri = Uri::from(format!("file:///test{}.rs", MAX_DIAGNOSTIC_ENTRIES + 9));
        assert!(cache.diagnostics(&newest).is_some());
    }

    #[test]
    fn test_diagnostics_replacing_existing_uri_does_not_trigger_eviction() {
        let mut cache = NotificationCache::new();
        let uri: Uri = Uri::from("file:///stable.rs");

        for i in 0..MAX_DIAGNOSTIC_ENTRIES {
            cache.store_diagnostics(
                &test_server(),
                &uri,
                Some(i32::try_from(i).unwrap()),
                vec![],
            );
        }
        assert_eq!(cache.diagnostics_count(), 1);
        assert!(cache.diagnostics(&uri).is_some());
    }

    #[test]
    fn test_diagnostics_republish_refreshes_eviction_order() {
        // #234 S2 / #266 S3 regression: an actively-edited file, republished
        // on every keystroke, must not be evicted ahead of a file that was
        // merely opened once and never touched again.
        let mut cache = NotificationCache::new();
        let actively_edited: Uri = Uri::from("file:///keep.rs");
        cache.store_diagnostics(&test_server(), &actively_edited, Some(1), vec![]);

        // Fill the rest of the cache with untouched entries.
        for i in 0..MAX_DIAGNOSTIC_ENTRIES - 1 {
            let uri: Uri = Uri::from(format!("file:///untouched{i}.rs"));
            cache.store_diagnostics(&test_server(), &uri, Some(1), vec![]);
        }
        assert_eq!(cache.diagnostics_count(), MAX_DIAGNOSTIC_ENTRIES);

        // Republish the actively-edited file -- this must move it to the
        // back of the eviction order, not leave it at its original (oldest)
        // position.
        cache.store_diagnostics(&test_server(), &actively_edited, Some(2), vec![]);

        // One more new URI arrives, exceeding the cap by one: the oldest
        // *untouched* entry must be evicted, not the republished one.
        let overflow: Uri = Uri::from("file:///overflow.rs");
        cache.store_diagnostics(&test_server(), &overflow, Some(1), vec![]);

        assert!(
            cache.diagnostics(&actively_edited).is_some(),
            "republished entry must survive eviction after being refreshed"
        );
        let oldest_untouched: Uri = Uri::from("file:///untouched0.rs");
        assert!(
            cache.diagnostics(&oldest_untouched).is_none(),
            "the oldest never-republished entry must be evicted instead"
        );
        assert!(cache.diagnostics(&overflow).is_some());
    }

    #[test]
    fn test_store_diagnostics_no_version() {
        let mut cache = NotificationCache::new();
        let uri: Uri = Uri::from("file:///test.rs");

        cache.store_diagnostics(&test_server(), &uri, None, vec![]);
        let stored = cache.diagnostics(&uri).unwrap();
        assert_eq!(stored.version, None);
    }

    /// #266/#276: once the *aggregate* cache is full, a noisy server that has
    /// grown far past its fair share must have its own oldest entries
    /// evicted, never a quiet server's, even though both share one
    /// `NotificationCache` and the noisy server was allowed to keep growing
    /// past its static equal share while the aggregate still had room.
    #[test]
    fn test_noisy_server_does_not_evict_quiet_server_entries() {
        let mut cache = NotificationCache::new();
        cache.set_diagnostics_route_count(2);
        let noisy = ServerId::from_static("noisy");
        let quiet = ServerId::from_static("quiet");

        let quiet_uri: Uri = Uri::from("file:///quiet/only_file.rs");
        cache.store_diagnostics(&quiet, &quiet_uri, Some(1), vec![]);

        // Drive the noisy server well past the aggregate cap -- it must be
        // allowed to consume nearly all of it since the quiet server leaves
        // the rest unused (#276), and once the aggregate is full it must
        // only evict its own oldest entries.
        for i in 0..MAX_DIAGNOSTIC_ENTRIES + 50 {
            let uri: Uri = Uri::from(format!("file:///noisy/file{i}.rs"));
            cache.store_diagnostics(&noisy, &uri, Some(1), vec![]);
        }

        assert_eq!(cache.diagnostics_count(), MAX_DIAGNOSTIC_ENTRIES);
        assert!(
            cache.diagnostics(&quiet_uri).is_some(),
            "quiet server's only entry must survive the noisy server's overflow"
        );

        let noisy_first: Uri = Uri::from("file:///noisy/file0.rs");
        assert!(
            cache.diagnostics(&noisy_first).is_none(),
            "noisy server's own oldest entries must be evicted once the aggregate cache is full"
        );
    }

    /// #276: a dominant server must be able to exceed its static equal share
    /// of the budget while other registered diagnostics-route servers are
    /// idle -- eviction is work-conserving and only triggers once the
    /// *aggregate* cache reaches `MAX_DIAGNOSTIC_ENTRIES`, not once a single
    /// server passes `MAX_DIAGNOSTIC_ENTRIES / diagnostics_route_count`.
    #[test]
    fn test_dominant_server_exceeds_equal_share_while_others_idle() {
        let mut cache = NotificationCache::new();
        cache.set_diagnostics_route_count(4);
        let dominant = ServerId::from_static("dominant");

        let equal_share = MAX_DIAGNOSTIC_ENTRIES / 4;
        let more_than_share = equal_share + 100;
        for i in 0..more_than_share {
            let uri: Uri = Uri::from(format!("file:///file{i}.rs"));
            cache.store_diagnostics(&dominant, &uri, Some(1), vec![]);
        }
        assert_eq!(
            cache.diagnostics_count(),
            more_than_share,
            "a dominant server must be able to exceed its static equal share while the aggregate has room"
        );

        // The other three registered servers never write anything, so the
        // dominant server can keep growing all the way to the full budget.
        for i in more_than_share..MAX_DIAGNOSTIC_ENTRIES {
            let uri: Uri = Uri::from(format!("file:///file{i}.rs"));
            cache.store_diagnostics(&dominant, &uri, Some(1), vec![]);
        }
        assert_eq!(cache.diagnostics_count(), MAX_DIAGNOSTIC_ENTRIES);
    }

    /// M1: eviction-target ties (multiple servers holding the same entry
    /// count) must resolve deterministically, not depend on `HashMap`'s
    /// per-process randomized iteration order. This pins the exact winner
    /// rather than only checking repeat-call stability -- stability across
    /// calls would hold trivially even without the fix, since a single
    /// `HashMap` instance's iteration order does not change between calls
    /// within one process; the real risk is a *different* winner on a
    /// *different* process run, which this test can't observe directly, but
    /// the pinned assertion below only passes because the tie-break key
    /// (`(order.len(), id.as_str())`) is unique per server -- no two
    /// distinct `ServerId`s can ever share it, so `max_by_key` never
    /// actually has a tie left to resolve by iteration order.
    #[test]
    fn test_eviction_target_tie_break_is_deterministic() {
        let mut cache = NotificationCache::new();
        cache.set_diagnostics_route_count(1000); // fair share floors at 1

        let a = ServerId::from_static("a");
        let b = ServerId::from_static("b");
        for i in 0..2 {
            let uri: Uri = Uri::from(format!("file:///a/file{i}.rs"));
            cache.store_diagnostics(&a, &uri, Some(1), vec![]);
        }
        for i in 0..2 {
            let uri: Uri = Uri::from(format!("file:///b/file{i}.rs"));
            cache.store_diagnostics(&b, &uri, Some(1), vec![]);
        }

        // `a` and `b` are tied at 2 entries each, both over the floor-1
        // share -- `"b"` sorts after `"a"` lexicographically, so it is the
        // one always picked.
        let writer = ServerId::from_static("writer");
        assert_eq!(cache.server_to_evict_from(&writer), Some(b));
    }

    /// M2: `server_to_evict_from`'s "largest in-share server" fallback is
    /// reachable and correct through the public `store_diagnostics` API,
    /// not just in isolation -- a brand-new server's first write must still
    /// evict something when the aggregate cache is already full purely from
    /// other servers that are each individually within their fair share.
    /// Without this fallback there would be nothing to evict from (the
    /// writer has no entries yet, and no one else exceeds their share) and
    /// the aggregate could grow past `MAX_DIAGNOSTIC_ENTRIES`.
    #[test]
    fn test_new_writer_still_evicts_when_every_existing_server_is_in_share() {
        let mut cache = NotificationCache::new();
        cache.set_diagnostics_route_count(2); // fair share = 500 each

        let a = ServerId::from_static("a");
        let b = ServerId::from_static("b");
        for i in 0..500 {
            let uri: Uri = Uri::from(format!("file:///a/file{i}.rs"));
            cache.store_diagnostics(&a, &uri, Some(1), vec![]);
        }
        for i in 0..500 {
            let uri: Uri = Uri::from(format!("file:///b/file{i}.rs"));
            cache.store_diagnostics(&b, &uri, Some(1), vec![]);
        }
        assert_eq!(cache.diagnostics_count(), MAX_DIAGNOSTIC_ENTRIES);

        // `c` has never written before -- its very first write hits a full,
        // entirely-in-share aggregate.
        let c = ServerId::from_static("c");
        let new_uri: Uri = Uri::from("file:///c/first.rs");
        cache.store_diagnostics(&c, &new_uri, Some(1), vec![]);

        assert_eq!(
            cache.diagnostics_count(),
            MAX_DIAGNOSTIC_ENTRIES,
            "the aggregate cap must still be enforced even when every existing server is within share"
        );
        assert!(cache.diagnostics(&new_uri).is_some());

        // `a` and `b` are tied at 500 entries each; the deterministic
        // tie-break in `server_to_evict_from` picks `b`, so `b`'s oldest
        // entry is the one evicted, not `a`'s.
        let b_oldest: Uri = Uri::from("file:///b/file0.rs");
        assert!(
            cache.diagnostics(&b_oldest).is_none(),
            "the largest in-share server (tie-broken to b) must lose its oldest entry"
        );
        assert!(
            cache
                .diagnostics(&Uri::from("file:///a/file0.rs".to_owned()))
                .is_some(),
            "the other in-share server must be untouched"
        );
    }

    /// Re-publishing diagnostics for a URI under its existing owner must not
    /// count as a new entry against that server's budget.
    #[test]
    fn test_repeated_writes_same_owner_do_not_grow_order_map() {
        let mut cache = NotificationCache::new();
        let server = ServerId::from_static("server");
        let uri: Uri = Uri::from("file:///test.rs");

        let max_version = i32::try_from(MAX_DIAGNOSTIC_ENTRIES).unwrap() + 10;
        for version in 0..max_version {
            cache.store_diagnostics(&server, &uri, Some(version), vec![]);
        }

        assert_eq!(cache.diagnostics_count(), 1);
        let stored = cache.diagnostics(&uri).unwrap();
        assert_eq!(
            stored.version.map(DocumentVersion::get),
            Some(max_version - 1)
        );
    }

    /// If a URI's diagnostics route changes to a different server (e.g.
    /// after a respawn rebind), the entry must move to the new owner's
    /// order map rather than staying attributed to the old one.
    #[test]
    fn test_store_diagnostics_reassigns_ownership() {
        let mut cache = NotificationCache::new();
        let old_owner = ServerId::from_static("old");
        let new_owner = ServerId::from_static("new");
        let uri: Uri = Uri::from("file:///test.rs");

        cache.store_diagnostics(&old_owner, &uri, Some(1), vec![]);
        cache.store_diagnostics(&new_owner, &uri, Some(2), vec![]);

        assert_eq!(cache.diagnostics_count(), 1);
        let stored = cache.diagnostics(&uri).unwrap();
        assert_eq!(stored.version.map(DocumentVersion::get), Some(2));

        // The old owner's order map must no longer reference this URI:
        // filling the old owner's budget with fresh entries must not evict
        // this URI a second time (it's not there to evict) nor corrupt state.
        for i in 0..MAX_DIAGNOSTIC_ENTRIES + 5 {
            let other: Uri = Uri::from(format!("file:///old/file{i}.rs"));
            cache.store_diagnostics(&old_owner, &other, Some(1), vec![]);
        }
        assert!(cache.diagnostics(&uri).is_some());
    }

    /// #290: `diagnostics_owner` is what a cache-only read (e.g.
    /// `get_cached_diagnostics`) uses to resolve the publishing server's
    /// negotiated position encoding, so both branches -- an owner on record
    /// and none -- must behave correctly.
    #[test]
    fn test_diagnostics_owner_returns_publisher_after_store() {
        let mut cache = NotificationCache::new();
        let server = ServerId::from_static("rust");
        let uri: Uri = Uri::from("file:///main.rs");

        cache.store_diagnostics(&server, &uri, Some(1), vec![]);

        assert_eq!(cache.diagnostics_owner(&uri), Some(&server));
    }

    #[test]
    fn test_diagnostics_owner_none_for_untracked_uri() {
        let cache = NotificationCache::new();
        let uri: Uri = Uri::from("file:///never-seen.rs");

        assert_eq!(cache.diagnostics_owner(&uri), None);
    }

    /// Reassigning ownership (see `test_store_diagnostics_reassigns_ownership`
    /// above) must also update `diagnostics_owner`, not just the cached
    /// content -- otherwise a stale owner's encoding would be used to
    /// convert a different server's diagnostics.
    #[test]
    fn test_diagnostics_owner_reflects_reassigned_ownership() {
        let mut cache = NotificationCache::new();
        let old_owner = ServerId::from_static("old");
        let new_owner = ServerId::from_static("new");
        let uri: Uri = Uri::from("file:///test.rs");

        cache.store_diagnostics(&old_owner, &uri, Some(1), vec![]);
        assert_eq!(cache.diagnostics_owner(&uri), Some(&old_owner));

        cache.store_diagnostics(&new_owner, &uri, Some(2), vec![]);
        assert_eq!(cache.diagnostics_owner(&uri), Some(&new_owner));
    }

    /// #266 S2: clearing one server's diagnostics must not disturb another
    /// server's cached entries.
    #[test]
    fn test_clear_server_diagnostics_scopes_to_one_server() {
        let mut cache = NotificationCache::new();
        let crashed = ServerId::from_static("crashed");
        let healthy = ServerId::from_static("healthy");

        let crashed_uri: Uri = Uri::from("file:///crashed/main.py");
        let healthy_uri: Uri = Uri::from("file:///healthy/main.rs");
        cache.store_diagnostics(&crashed, &crashed_uri, Some(1), vec![]);
        cache.store_diagnostics(&healthy, &healthy_uri, Some(1), vec![]);

        cache.clear_server_diagnostics(&crashed);

        assert!(cache.diagnostics(&crashed_uri).is_none());
        assert!(cache.diagnostics(&healthy_uri).is_some());
        assert_eq!(cache.diagnostics_count(), 1);

        // Idempotent / no-op for a server with no (or no longer any) entries.
        cache.clear_server_diagnostics(&crashed);
        assert_eq!(cache.diagnostics_count(), 1);
    }

    /// #359: `mark_push_degraded` must be scoped per server and, once set,
    /// stay set -- there is no "unmark" operation, since only a full mcpls
    /// process restart actually restores push diagnostics for a respawned
    /// server.
    #[test]
    fn test_push_degraded_is_scoped_per_server_and_permanent() {
        let mut cache = NotificationCache::new();
        let degraded = ServerId::from_static("degraded");
        let healthy = ServerId::from_static("healthy");

        assert!(!cache.is_push_degraded(&degraded));
        assert!(!cache.is_push_degraded(&healthy));

        cache.mark_push_degraded(&degraded);

        assert!(cache.is_push_degraded(&degraded));
        assert!(!cache.is_push_degraded(&healthy));

        // Marking again is idempotent.
        cache.mark_push_degraded(&degraded);
        assert!(cache.is_push_degraded(&degraded));
    }

    /// #276: `set_diagnostics_route_count` shrinking a server's fair share
    /// must not retroactively evict any of its already-cached entries --
    /// eviction is work-conserving and only fires once the *aggregate* cache
    /// is full. Once full, though, the shrunk share is what makes that
    /// server the eviction target for a *different* server's write, rather
    /// than the write that actually needed room being rejected or evicting
    /// its own (nonexistent) entries.
    #[test]
    fn test_shrinking_budget_affects_eviction_target_not_existing_entries() {
        let mut cache = NotificationCache::new();
        let server = ServerId::from_static("server");

        for i in 0..MAX_DIAGNOSTIC_ENTRIES {
            let uri: Uri = Uri::from(format!("file:///file{i}.rs"));
            cache.store_diagnostics(&server, &uri, Some(1), vec![]);
        }
        assert_eq!(
            cache.diagnostics_count(),
            MAX_DIAGNOSTIC_ENTRIES,
            "filling to the aggregate cap must not evict anything early"
        );

        // A drastic shrink relative to the entries `server` already holds --
        // must not evict anything by itself.
        cache.set_diagnostics_route_count(4);
        assert_eq!(cache.diagnostics_count(), MAX_DIAGNOSTIC_ENTRIES);

        // A different server's first write, once the aggregate is full,
        // evicts from `server` (now far over its shrunk share) instead.
        let other = ServerId::from_static("other");
        let new_uri: Uri = Uri::from("file:///other/new.rs");
        cache.store_diagnostics(&other, &new_uri, Some(1), vec![]);

        assert_eq!(cache.diagnostics_count(), MAX_DIAGNOSTIC_ENTRIES);
        assert!(cache.diagnostics(&new_uri).is_some());
        let server_oldest: Uri = Uri::from("file:///file0.rs");
        assert!(
            cache.diagnostics(&server_oldest).is_none(),
            "the pre-existing server's oldest entry, now far over its shrunk share, must be evicted"
        );
    }

    /// #283: an external `NotificationCache` consumer that never calls
    /// `set_diagnostics_route_count` must still get fair-share partitioning
    /// once more than one server has written an entry -- the pre-#266
    /// regression this guards against is an unset count silently giving one
    /// server the entire aggregate budget, letting it starve a quiet server.
    #[test]
    fn test_fair_share_applies_by_default_without_explicit_route_count() {
        let mut cache = NotificationCache::new();
        let noisy = ServerId::from_static("noisy");
        let quiet = ServerId::from_static("quiet");

        let quiet_uri: Uri = Uri::from("file:///quiet/only_file.rs");
        cache.store_diagnostics(&quiet, &quiet_uri, Some(1), vec![]);

        // `set_diagnostics_route_count` is deliberately never called here.
        for i in 0..MAX_DIAGNOSTIC_ENTRIES + 50 {
            let uri: Uri = Uri::from(format!("file:///noisy/file{i}.rs"));
            cache.store_diagnostics(&noisy, &uri, Some(1), vec![]);
        }

        assert_eq!(cache.diagnostics_count(), MAX_DIAGNOSTIC_ENTRIES);
        assert!(
            cache.diagnostics(&quiet_uri).is_some(),
            "quiet server's only entry must survive even without ever calling \
             set_diagnostics_route_count"
        );
        let noisy_first: Uri = Uri::from("file:///noisy/file0.rs");
        assert!(
            cache.diagnostics(&noisy_first).is_none(),
            "the noisy server, now auto-derived as one of two servers sharing the budget, \
             must still lose its own oldest entries once over its fair share"
        );
    }

    /// #283: with only one server ever writing, the auto-derived fair-share
    /// count (from `order.len()`) must stay `1`, letting that
    /// server use the whole aggregate budget -- the same as the old default
    /// of `1` when the setter went uncalled, not a regression for the
    /// common single-server case.
    #[test]
    fn test_single_server_gets_full_budget_without_explicit_route_count() {
        let mut cache = NotificationCache::new();

        for i in 0..MAX_DIAGNOSTIC_ENTRIES {
            let uri: Uri = Uri::from(format!("file:///file{i}.rs"));
            cache.store_diagnostics(&test_server(), &uri, Some(1), vec![]);
        }

        assert_eq!(cache.diagnostics_count(), MAX_DIAGNOSTIC_ENTRIES);
    }

    /// #284: when the cache is full and a server's own entry must be
    /// evicted, an entry with an empty (`[]`) diagnostics list -- a file
    /// reported as now clean -- must be evicted ahead of an older entry that
    /// still carries real diagnostics, even though the empty entry is not
    /// that server's strictly-oldest entry.
    #[test]
    fn test_empty_diagnostics_entries_evicted_before_non_empty_ones() {
        let mut cache = NotificationCache::new();
        let server = test_server();

        let important: Uri = Uri::from("file:///important.rs");
        cache.store_diagnostics(
            &server,
            &important,
            Some(1),
            vec![minimal_diagnostic("real error".to_string())],
        );

        // Fill the rest of the budget with empty ("file is clean") entries,
        // all published after `important` and so all newer in eviction
        // order.
        for i in 0..MAX_DIAGNOSTIC_ENTRIES - 1 {
            let uri: Uri = Uri::from(format!("file:///clean{i}.rs"));
            cache.store_diagnostics(&server, &uri, Some(1), vec![]);
        }
        assert_eq!(cache.diagnostics_count(), MAX_DIAGNOSTIC_ENTRIES);

        // One more new URI exceeds the cap: `important` is the strictly
        // oldest entry, but it must survive in favor of the oldest *empty*
        // entry instead.
        let overflow: Uri = Uri::from("file:///overflow.rs");
        cache.store_diagnostics(&server, &overflow, Some(1), vec![]);

        assert!(
            cache.diagnostics(&important).is_some(),
            "a non-empty entry must survive eviction over empty entries, even though it is older"
        );
        let oldest_clean: Uri = Uri::from("file:///clean0.rs");
        assert!(
            cache.diagnostics(&oldest_clean).is_none(),
            "the oldest empty entry must be evicted instead of the older non-empty one"
        );
        assert!(cache.diagnostics(&overflow).is_some());
    }

    /// #284: storing an empty diagnostics list must still create a fully
    /// tracked, cacheable entry -- eviction priority changes which entry is
    /// removed once the cache is full, but does not change what gets stored
    /// in the first place. See the `tracked` field semantics in
    /// `mcp::server::ResourceDiagnosticsResponse` for why callers rely on
    /// this: a `[]` publish for a previously-tracked URI must read back as
    /// "tracked, zero diagnostics", not as untracked.
    #[test]
    fn test_empty_diagnostics_entry_is_still_tracked_until_evicted() {
        let mut cache = NotificationCache::new();
        let uri: Uri = Uri::from("file:///clean.rs");

        cache.store_diagnostics(&test_server(), &uri, Some(1), vec![]);

        let stored = cache.diagnostics(&uri);
        assert!(
            stored.is_some(),
            "an empty-diagnostics entry must still be tracked"
        );
        assert_eq!(stored.unwrap().diagnostics.len(), 0);
    }

    /// #284 S1: an over-share server's own empty ("clean") entry must be
    /// evicted before a *different* over-share server's real diagnostics are
    /// destroyed, even when the fairness-selected victim (the largest
    /// over-share server) itself holds no empty entry of its own.
    #[test]
    fn test_over_share_servers_empty_entry_evicted_before_a_different_servers_real_diagnostic() {
        let mut cache = NotificationCache::new();
        cache.set_diagnostics_route_count(3); // fair share = 333

        let a = ServerId::from_static("a"); // over share, all real diagnostics
        let b = ServerId::from_static("b"); // over share, all empty/clean
        let c = ServerId::from_static("c"); // within share

        for i in 0..500 {
            let uri: Uri = Uri::from(format!("file:///a/file{i}.rs"));
            cache.store_diagnostics(
                &a,
                &uri,
                Some(1),
                vec![minimal_diagnostic(format!("error {i}"))],
            );
        }
        for i in 0..400 {
            let uri: Uri = Uri::from(format!("file:///b/file{i}.rs"));
            cache.store_diagnostics(&b, &uri, Some(1), vec![]);
        }
        for i in 0..100 {
            let uri: Uri = Uri::from(format!("file:///c/file{i}.rs"));
            cache.store_diagnostics(&c, &uri, Some(1), vec![]);
        }
        assert_eq!(cache.diagnostics_count(), MAX_DIAGNOSTIC_ENTRIES);

        // One more write from `a` (the fairness-selected victim, being the
        // largest over-share server) must not destroy any of `a`'s real
        // diagnostics: `b`, also over its share, has an empty entry to give
        // up instead.
        let overflow: Uri = Uri::from("file:///a/overflow.rs");
        cache.store_diagnostics(
            &a,
            &overflow,
            Some(1),
            vec![minimal_diagnostic("overflow error".to_string())],
        );

        for i in 0..500 {
            let uri: Uri = Uri::from(format!("file:///a/file{i}.rs"));
            assert!(
                cache.diagnostics(&uri).is_some(),
                "server a's real diagnostics must all survive; b has an empty entry to lose \
                 instead"
            );
        }
        let b_oldest: Uri = Uri::from("file:///b/file0.rs");
        assert!(
            cache.diagnostics(&b_oldest).is_none(),
            "b's oldest empty entry must be evicted instead of a's real diagnostics"
        );
        assert!(cache.diagnostics(&overflow).is_some());
    }

    /// #284: a URI that transitions non-empty -> empty -> non-empty must not
    /// be treated as still-empty for eviction priority after the second
    /// transition -- emptiness tracking must reflect the *current* state,
    /// not the URI's history.
    #[test]
    fn test_dirty_then_clean_then_dirty_again_updates_emptiness_tracking() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        let uri: Uri = Uri::from("file:///flapping.rs");

        cache.store_diagnostics(
            &server,
            &uri,
            Some(1),
            vec![minimal_diagnostic("first error".to_string())],
        );
        cache.store_diagnostics(&server, &uri, Some(2), vec![]); // now clean
        cache.store_diagnostics(
            &server,
            &uri,
            Some(3),
            vec![minimal_diagnostic("second error".to_string())],
        ); // dirty again

        // Fill the rest of the budget with genuinely empty entries -- if
        // `uri` were still (wrongly) tracked as empty, one of these would be
        // evicted in its place instead of `uri` being left alone.
        for i in 0..MAX_DIAGNOSTIC_ENTRIES - 1 {
            let other: Uri = Uri::from(format!("file:///clean{i}.rs"));
            cache.store_diagnostics(&server, &other, Some(1), vec![]);
        }
        assert_eq!(cache.diagnostics_count(), MAX_DIAGNOSTIC_ENTRIES);

        let overflow: Uri = Uri::from("file:///overflow.rs");
        cache.store_diagnostics(&server, &overflow, Some(1), vec![]);

        let stored = cache.diagnostics(&uri);
        assert!(
            stored.is_some_and(|info| info.diagnostics.len() == 1),
            "the re-dirtied entry must survive and keep its real diagnostic, not be mistaken \
             for an empty entry"
        );
    }

    /// `set_diagnostics_route_count(0)` must clamp to `1`, not panic via
    /// division by zero in `per_server_budget`.
    #[test]
    fn test_set_diagnostics_route_count_zero_clamps_to_one() {
        let mut cache = NotificationCache::new();
        cache.set_diagnostics_route_count(0);

        for i in 0..MAX_DIAGNOSTIC_ENTRIES + 5 {
            let uri: Uri = Uri::from(format!("file:///file{i}.rs"));
            cache.store_diagnostics(&test_server(), &uri, Some(1), vec![]);
        }

        assert_eq!(cache.diagnostics_count(), MAX_DIAGNOSTIC_ENTRIES);
    }

    // Transition logic is unit-tested in `bridge::indexing`; these tests only cover delegation wiring.

    #[test]
    fn test_indexing_state_defaults_unknown() {
        let cache = NotificationCache::new();
        assert_eq!(cache.indexing_state(&test_server()), IndexingState::Unknown);
    }

    #[test]
    fn test_observe_indexing_signal_delegates_to_tracker() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        cache.observe_indexing_signal(
            &server,
            "experimental/serverStatus",
            Some(&serde_json::json!({"quiescent": false})),
        );
        assert_eq!(cache.indexing_state(&server), IndexingState::Loading);
    }

    #[test]
    fn test_reset_indexing_state_delegates_to_tracker() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        cache.observe_indexing_signal(
            &server,
            "experimental/serverStatus",
            Some(&serde_json::json!({"quiescent": false})),
        );
        cache.reset_indexing_state(&server, IndexingReset::Forget);
        assert_eq!(cache.indexing_state(&server), IndexingState::Unknown);
    }

    fn file_uri(path: &str) -> Uri {
        Uri::from(format!("file:///ws/{path}"))
    }

    fn published(source: &str) -> PublishedDiagnosticsUri {
        PublishedDiagnosticsUri::for_test(file_uri(source), file_uri("main.rs"))
    }

    fn equivalent_spelling(
        roots: &crate::bridge::WorkspaceRoots,
        canonical_path: &std::path::Path,
        spelling: &str,
    ) -> PublishedDiagnosticsUri {
        let canonical = crate::bridge::path_to_uri(canonical_path).unwrap();
        let source = crate::lsp::BoundedUri::try_from(Uri::from(
            canonical.as_ref().replace("a.rs", spelling),
        ))
        .unwrap();
        PublishedDiagnosticsUri::from_canonical_path(
            &source,
            canonical_path,
            CanonicalForm::Resolved,
            roots,
        )
        .unwrap()
    }

    /// #1072: a spelling that resolves to the canonical path but differs as a
    /// key must be indexed as an alias, or a read through the canonical URI
    /// misses it.
    #[test]
    fn test_equivalent_spelling_is_readable_through_the_canonical_uri() {
        let dir = tempfile::tempdir().unwrap();
        let roots = crate::bridge::WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap();
        let canonical_path = dir.path().canonicalize().unwrap().join("a.rs");
        let canonical = crate::bridge::path_to_uri(&canonical_path).unwrap();
        let published = equivalent_spelling(&roots, &canonical_path, "%61.rs");
        assert_ne!(published.source(), published.canonical());

        let mut cache = NotificationCache::new();
        cache.store_published_diagnostics(
            &test_server(),
            &published,
            None,
            vec![diagnostic_at(1, "e")],
        );

        assert!(cache.diagnostic_sources(&canonical).merge().is_some());
    }

    /// #1072 (S4): the cap admission uses the same key predicate as the stored
    /// spelling, so a path-equal alias cannot evict the aliases it joins.
    #[test]
    fn test_equivalent_spelling_beyond_the_cap_is_dropped() {
        const SPELLINGS: [&str; 9] = [
            "%61.rs",
            "a%2Ers",
            "%61%2Ers",
            "a.%72s",
            "%61.%72s",
            "a%2E%72s",
            "%61%2E%72s",
            "a%2Er%73",
            "a.r%73",
        ];
        assert_eq!(SPELLINGS.len(), MAX_SOURCES_PER_FILE + 1);
        let dir = tempfile::tempdir().unwrap();
        let roots = crate::bridge::WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap();
        let canonical_path = dir.path().canonicalize().unwrap().join("a.rs");
        let canonical = crate::bridge::path_to_uri(&canonical_path).unwrap();
        let server = test_server();
        let mut cache = NotificationCache::new();
        for (n, spelling) in SPELLINGS.iter().enumerate() {
            cache.store_published_diagnostics(
                &server,
                &equivalent_spelling(&roots, &canonical_path, spelling),
                None,
                vec![diagnostic_at(u32::try_from(n).unwrap(), &format!("s{n}"))],
            );
        }

        let shown = messages(&cache.diagnostic_sources(&canonical).merge().unwrap());
        assert_eq!(shown.len(), MAX_SOURCES_PER_FILE, "{shown:?}");
        assert!(shown.contains(&"s0".to_owned()), "oldest alias kept");
        assert!(!shown.contains(&"s8".to_owned()), "ninth alias dropped");
    }

    /// #1072: a Node server publishes `d%3A`, mcpls keys on `D:`.
    #[cfg(windows)]
    #[test]
    fn test_percent_encoded_drive_is_readable_through_the_canonical_uri() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        let roots = crate::bridge::WorkspaceRoots::for_test(vec![r"D:\ws".into()], vec![]);
        let canonical_path = std::path::Path::new(r"D:\ws\a.rs");
        let canonical = crate::bridge::path_to_uri(canonical_path).unwrap();
        let source = crate::lsp::BoundedUri::try_from(Uri::from("file:///d%3A/ws/a.rs")).unwrap();
        let published = PublishedDiagnosticsUri::from_canonical_path(
            &source,
            canonical_path,
            CanonicalForm::Resolved,
            &roots,
        )
        .unwrap();
        cache.store_published_diagnostics(&server, &published, None, vec![diagnostic_at(1, "e")]);

        assert!(cache.diagnostic_sources(&canonical).merge().is_some());
    }

    fn diagnostic_at(line: u32, message: &str) -> LspDiagnostic {
        let mut diagnostic = minimal_diagnostic(message.to_owned());
        diagnostic.range.start.line = line;
        diagnostic.range.end.line = line;
        diagnostic
    }

    fn merged(cache: &NotificationCache) -> Option<DiagnosticInfo> {
        cache.diagnostic_sources(&file_uri("main.rs")).merge()
    }

    fn messages(info: &DiagnosticInfo) -> Vec<String> {
        info.diagnostics
            .iter()
            .map(|d| message_as_str(&d.message).to_owned())
            .collect()
    }

    /// #1005: every spelling of the routed server, nobody else's.
    #[test]
    fn test_pushed_diagnostics_of_reads_every_spelling_of_one_server() {
        let mut cache = NotificationCache::new();
        let (server, other) = (test_server(), ServerId::from_static("other"));
        let from = |line| vec![diagnostic_at(line, "e")];
        cache.store_published_diagnostics(&server, &published("alias.rs"), None, from(1));
        cache.store_published_diagnostics(&server, &published("main.rs"), None, from(2));
        cache.store_published_diagnostics(&other, &published("other.rs"), None, from(3));

        let mut uris: Vec<_> = cache
            .pushed_diagnostics_of(&file_uri("main.rs"), &server)
            .into_iter()
            .map(|info| info.uri.as_ref().to_owned())
            .collect();
        uris.sort();

        assert_eq!(uris, ["file:///ws/alias.rs", "file:///ws/main.rs"]);
    }

    /// The rust-analyzer probe sequence: errors arrive on the alias path and
    /// an empty list on the canonical one.
    #[test]
    fn test_published_alias_errors_survive_empty_canonical_publish() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        let errors = vec![diagnostic_at(1, "e1"), diagnostic_at(2, "e2")];

        cache.store_published_diagnostics(&server, &published("alias.rs"), None, errors);
        cache.store_published_diagnostics(&server, &published("main.rs"), Some(3), vec![]);
        assert_eq!(messages(&merged(&cache).unwrap()), ["e1", "e2"]);

        cache.store_published_diagnostics(&server, &published("main.rs"), Some(4), vec![]);
        assert_eq!(messages(&merged(&cache).unwrap()), ["e1", "e2"]);

        cache.store_published_diagnostics(&server, &published("alias.rs"), None, vec![]);
        assert_eq!(merged(&cache).unwrap().diagnostics.len(), 0);
    }

    #[test]
    fn test_published_empty_publish_clears_only_its_own_source() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        cache.store_published_diagnostics(
            &server,
            &published("a1.rs"),
            None,
            vec![diagnostic_at(1, "e1")],
        );
        cache.store_published_diagnostics(
            &server,
            &published("a2.rs"),
            None,
            vec![diagnostic_at(2, "e2")],
        );
        assert_eq!(messages(&merged(&cache).unwrap()), ["e1", "e2"]);

        cache.store_published_diagnostics(&server, &published("a1.rs"), None, vec![]);

        assert_eq!(messages(&merged(&cache).unwrap()), ["e2"]);
    }

    /// Dedup must not depend on duplicates being adjacent after the sort.
    #[test]
    fn test_merge_removes_duplicates_sharing_a_start_with_another_diagnostic() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        let x = diagnostic_at(1, "x");
        let y = diagnostic_at(1, "y");
        cache.store_published_diagnostics(&server, &published("a1.rs"), None, vec![x.clone(), y]);
        cache.store_published_diagnostics(&server, &published("a2.rs"), None, vec![x]);

        assert_eq!(messages(&merged(&cache).unwrap()), ["x", "y"]);
    }

    #[test]
    fn test_merge_orders_by_range_start() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        cache.store_published_diagnostics(
            &server,
            &published("a1.rs"),
            None,
            vec![diagnostic_at(5, "late")],
        );
        cache.store_published_diagnostics(
            &server,
            &published("a2.rs"),
            None,
            vec![diagnostic_at(1, "early")],
        );

        assert_eq!(messages(&merged(&cache).unwrap()), ["early", "late"]);
    }

    #[test]
    fn test_merged_version_is_the_canonical_sources() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        cache.store_published_diagnostics(
            &server,
            &published("main.rs"),
            Some(7),
            vec![diagnostic_at(1, "a")],
        );
        cache.store_published_diagnostics(
            &server,
            &published("alias.rs"),
            None,
            vec![diagnostic_at(2, "b")],
        );
        assert_eq!(
            merged(&cache).unwrap().version.map(DocumentVersion::get),
            Some(7)
        );

        cache.store_published_diagnostics(
            &server,
            &published("main.rs"),
            Some(8),
            vec![diagnostic_at(1, "a")],
        );
        assert_eq!(
            merged(&cache).unwrap().version.map(DocumentVersion::get),
            Some(8)
        );
    }

    #[test]
    fn test_merge_is_bounded_by_the_entry_size_cap() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        let big = "x".repeat(200 * 1024);
        for source in [
            "a1.rs", "a2.rs", "a3.rs", "a4.rs", "a5.rs", "a6.rs", "a7.rs", "a8.rs",
        ] {
            let diagnostics = (0..4)
                .map(|n| diagnostic_at(n, &format!("{source}-{n}-{big}")))
                .collect();
            cache.store_published_diagnostics(&server, &published(source), None, diagnostics);
        }

        let info = merged(&cache).unwrap();

        let bytes = serde_json::to_vec(&info.diagnostics).unwrap().len();
        assert!(bytes <= MAX_DIAGNOSTICS_ENTRY_BYTES, "{bytes} bytes");
    }

    #[test]
    fn test_single_source_is_returned_unchanged() {
        let mut cache = NotificationCache::new();
        cache.store_published_diagnostics(
            &test_server(),
            &published("alias.rs"),
            Some(2),
            vec![diagnostic_at(1, "e")],
        );

        let info = merged(&cache).unwrap();

        assert_eq!(info.uri, file_uri("alias.rs"));
        assert_eq!(info.version.map(DocumentVersion::get), Some(2));
    }

    #[test]
    fn test_ninth_source_is_dropped_without_an_orphan_entry() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        for n in 0..MAX_SOURCES_PER_FILE {
            cache.store_published_diagnostics(
                &server,
                &published(&format!("a{n}.rs")),
                None,
                vec![diagnostic_at(1, "e")],
            );
        }

        cache.store_published_diagnostics(
            &server,
            &published("extra.rs"),
            None,
            vec![diagnostic_at(9, "extra")],
        );

        assert_eq!(cache.diagnostics_count(), MAX_SOURCES_PER_FILE);
        assert!(cache.diagnostics(&file_uri("extra.rs")).is_none());
        assert!(!messages(&merged(&cache).unwrap()).contains(&"extra".to_owned()));
    }

    /// #704: a file whose newer publish was lost reads as lost, not as the
    /// older content or as pending, until the owner publishes it again.
    #[test]
    fn test_lost_publish_replaces_older_entry_with_a_lost_mark() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        let uri = file_uri("a.rs");
        cache.store_diagnostics(&server, &uri, None, vec![diagnostic_at(1, "old")]);

        let lost = [PublishedDiagnosticsUri::for_test(uri.clone(), uri.clone())];
        let changed = cache.record_lost_files(&server, &lost);

        assert_eq!(changed, [DiagnosticsKey::of(&uri)]);
        assert!(!cache.has_diagnostics(&uri));
        assert_eq!(
            cache.availability(&uri, Some(&server)),
            DiagnosticsAvailability::Evicted
        );
        cache.store_diagnostics(&server, &uri, None, vec![diagnostic_at(2, "new")]);
        assert_eq!(
            cache.availability(&uri, Some(&server)),
            DiagnosticsAvailability::Published
        );
        cache.assert_consistent();
    }

    /// #779: a batch naming files repeatedly announces each changed file once.
    #[test]
    fn test_lost_publish_batch_reports_each_changed_file_once_in_key_order() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        let lost = |name: &str| {
            let uri = file_uri(name);
            PublishedDiagnosticsUri::for_test(uri.clone(), uri)
        };
        let batch: Vec<_> = (0..1000)
            .rev()
            .flat_map(|n| {
                let name = format!("f{n:04}.rs");
                [lost(&name), lost(&name)]
            })
            .collect();

        let changed = cache.record_lost_files(&server, &batch);

        let expected: Vec<_> = (0..1000)
            .map(|n| DiagnosticsKey::of(&file_uri(&format!("f{n:04}.rs"))))
            .collect();
        assert_eq!(changed, expected);
    }

    /// lsp/014: a publish whose file is unknown makes every file the server
    /// pushed read as lost, and the files it never published for as evicted;
    /// another owner's entries stay.
    #[test]
    fn test_unidentified_loss_evicts_every_pushed_entry_of_the_owner_only() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        let other = ServerId::from_static("other");
        let (a, b, theirs, never) = (
            file_uri("a.rs"),
            file_uri("b.rs"),
            file_uri("theirs.rs"),
            file_uri("never.rs"),
        );
        cache.store_diagnostics(&server, &a, None, vec![diagnostic_at(1, "a")]);
        cache.store_diagnostics(&server, &b, None, Vec::new());
        cache.store_diagnostics(&other, &theirs, None, vec![diagnostic_at(1, "t")]);

        let changed = cache.record_unidentified_loss(&server);

        assert_eq!(changed, [DiagnosticsKey::of(&a), DiagnosticsKey::of(&b)]);
        for uri in [&a, &b, &never] {
            assert!(!cache.has_diagnostics(uri));
            assert_eq!(
                cache.availability(uri, Some(&server)),
                DiagnosticsAvailability::Evicted,
                "{}",
                uri.as_ref()
            );
        }
        assert!(cache.has_diagnostics(&theirs));
        assert_eq!(
            cache.availability(&never, Some(&other)),
            DiagnosticsAvailability::Pending
        );
        assert_eq!(
            cache.record_unidentified_loss(&server),
            Vec::<DiagnosticsKey>::new()
        );
        cache.assert_consistent();
    }

    /// lsp/014 FR-003: a file whose clean entry was capacity-evicted must not
    /// keep reading as published-clean after a publish that could not be read.
    #[test]
    fn test_unidentified_loss_turns_clean_capacity_marks_into_lost_ones() {
        let mut cache = full_cache(true);
        evict_one(&mut cache);
        let server = test_server();
        let evicted = first_uri();
        assert_eq!(
            cache.availability(&evicted, Some(&server)),
            DiagnosticsAvailability::Published
        );

        let changed = cache.record_unidentified_loss(&server);

        assert!(changed.contains(&DiagnosticsKey::of(&evicted)));
        assert_eq!(
            cache.availability(&evicted, Some(&server)),
            DiagnosticsAvailability::Evicted
        );
        cache.assert_consistent();
    }

    /// lsp/014: the next accepted write of the server ends the loss for its file.
    #[test]
    fn test_publish_after_an_unidentified_loss_restores_the_file() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        let uri = file_uri("a.rs");
        cache.store_diagnostics(&server, &uri, None, vec![diagnostic_at(1, "old")]);
        cache.record_unidentified_loss(&server);

        cache.store_diagnostics(&server, &uri, None, vec![diagnostic_at(2, "new")]);

        assert_eq!(
            cache.availability(&uri, Some(&server)),
            DiagnosticsAvailability::Published
        );
        cache.assert_consistent();
    }

    /// #742: a file that already carries a lost mark, or that still shows
    /// another owner's diagnostics, is not announced again.
    #[test]
    fn test_lost_publish_reports_only_files_whose_view_changed() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        let other = ServerId::from_static("other");
        let uri = file_uri("a.rs");
        let shared = file_uri("b.rs");
        let lost = |uri: &Uri| PublishedDiagnosticsUri::for_test(uri.clone(), uri.clone());
        cache.store_diagnostics(&other, &shared, None, vec![diagnostic_at(1, "theirs")]);

        let first = cache.record_lost_files(&server, &[lost(&uri), lost(&shared)]);
        let second = cache.record_lost_files(&server, &[lost(&uri), lost(&shared)]);

        assert_eq!(first, [DiagnosticsKey::of(&uri)]);
        assert!(second.is_empty(), "{second:?}");
        assert!(cache.has_diagnostics(&shared));
    }

    /// #738: a lost publish that could only be resolved lexically names the
    /// real file behind the symlink entry cached under that spelling.
    #[test]
    fn test_fallback_lost_publish_evicts_the_symlinked_entry() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        let link = file_uri("link.rs");
        let real = file_uri("main.rs");
        cache.store_published_diagnostics(
            &server,
            &PublishedDiagnosticsUri::for_test(link.clone(), real.clone()),
            None,
            vec![diagnostic_at(1, "old")],
        );
        assert!(cache.has_diagnostics(&real));

        let fallback = PublishedDiagnosticsUri::for_test_with_form(
            link.clone(),
            link,
            CanonicalForm::Fallback,
        );
        let changed = cache.record_lost_files(&server, &[fallback]);

        assert_eq!(changed, [DiagnosticsKey::of(&real)]);
        assert!(!cache.has_diagnostics(&real));
        cache.assert_consistent();
    }

    /// An unnamed loss marks the owner so an unknown file reads as possibly evicted.
    #[test]
    fn test_unnamed_lost_publishes_make_unknown_files_read_evicted() {
        let mut cache = NotificationCache::new();
        let server = test_server();

        cache.record_unnamed_loss(&server);

        assert_eq!(
            cache.availability(&file_uri("unknown.rs"), Some(&server)),
            DiagnosticsAvailability::Evicted
        );
    }

    /// #692: a refused publish is reported as dropped, so nothing is announced for it.
    #[test]
    fn test_a_publish_over_the_source_cap_is_reported_as_dropped() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        for n in 0..MAX_SOURCES_PER_FILE {
            let write = cache.write_published_diagnostics(
                &server,
                &published(&format!("a{n}.rs")),
                None,
                BoundedDiagnostics::new(&file_uri("a.rs"), vec![diagnostic_at(1, "e")]),
            );
            std::assert_matches!(write, PushWrite::Stored { .. });
        }

        let write = cache.write_published_diagnostics(
            &server,
            &published("extra.rs"),
            None,
            BoundedDiagnostics::new(&file_uri("a.rs"), vec![diagnostic_at(9, "extra")]),
        );

        std::assert_matches!(write, PushWrite::Dropped { .. });
    }

    #[test]
    fn test_republishing_an_indexed_source_at_the_cap_is_accepted() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        for n in 0..MAX_SOURCES_PER_FILE {
            cache.store_published_diagnostics(
                &server,
                &published(&format!("a{n}.rs")),
                None,
                vec![],
            );
        }

        cache.store_published_diagnostics(
            &server,
            &published("a0.rs"),
            None,
            vec![diagnostic_at(1, "again")],
        );

        assert_eq!(messages(&merged(&cache).unwrap()), ["again"]);
    }

    #[test]
    fn test_clear_server_diagnostics_prunes_the_source_index() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        cache.store_published_diagnostics(
            &server,
            &published("a1.rs"),
            None,
            vec![diagnostic_at(1, "e")],
        );

        cache.clear_server_diagnostics(&server);

        cache.assert_consistent();
        assert!(cache.files.is_empty());
        assert!(!cache.has_diagnostics(&file_uri("main.rs")));
        assert!(merged(&cache).is_none());
    }

    #[test]
    fn test_eviction_prunes_the_source_index() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        cache.store_published_diagnostics(&server, &published("a1.rs"), None, vec![]);
        for n in 0..MAX_DIAGNOSTIC_ENTRIES {
            let uri = Uri::from(format!("file:///other/{n}.rs"));
            cache.store_diagnostics(&server, &uri, None, vec![]);
        }

        assert!(cache.diagnostics(&file_uri("a1.rs")).is_none());
        cache.assert_consistent();
        assert!(
            !cache
                .files
                .contains_key(&DiagnosticsKey::of(&file_uri("main.rs")))
        );
    }

    #[test]
    fn test_diagnostics_owner_resolves_through_the_source_index() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        cache.store_published_diagnostics(&server, &published("alias.rs"), None, vec![]);

        assert_eq!(cache.diagnostics_owner(&file_uri("main.rs")), Some(&server));
    }

    /// S5: a server fanning one file out over many spellings must not be able
    /// to suppress the canonical publishes.
    #[test]
    fn test_canonical_source_is_admitted_when_aliases_fill_the_cap() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        for n in 0..MAX_SOURCES_PER_FILE {
            cache.store_published_diagnostics(
                &server,
                &published(&format!("a{n}.rs")),
                None,
                vec![diagnostic_at(
                    u32::try_from(n).unwrap(),
                    &format!("alias{n}"),
                )],
            );
        }

        cache.store_published_diagnostics(
            &server,
            &published("main.rs"),
            Some(5),
            vec![diagnostic_at(99, "canonical")],
        );

        let info = merged(&cache).unwrap();
        let shown = messages(&info);
        assert!(shown.contains(&"canonical".to_owned()), "{shown:?}");
        assert!(
            !shown.contains(&"alias0".to_owned()),
            "oldest alias is evicted"
        );
        assert_eq!(shown.len(), MAX_SOURCES_PER_FILE);
        assert_eq!(info.version.map(DocumentVersion::get), Some(5));
        assert_eq!(cache.diagnostics_count(), MAX_SOURCES_PER_FILE);
    }

    #[test]
    fn test_alias_beyond_the_cap_is_still_dropped_when_canonical_is_present() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        cache.store_published_diagnostics(&server, &published("main.rs"), None, vec![]);
        for n in 0..MAX_SOURCES_PER_FILE - 1 {
            cache.store_published_diagnostics(
                &server,
                &published(&format!("a{n}.rs")),
                None,
                vec![],
            );
        }

        cache.store_published_diagnostics(
            &server,
            &published("extra.rs"),
            None,
            vec![diagnostic_at(1, "x")],
        );

        assert!(cache.diagnostics(&file_uri("extra.rs")).is_none());
        assert!(cache.diagnostics(&file_uri("main.rs")).is_some());
    }

    /// The merge must not compare every diagnostic against every other one
    /// sharing its start: 8 sources of 3000 same-start diagnostics each.
    #[test]
    fn test_merge_handles_many_same_start_diagnostics_across_sources() {
        const PER_SOURCE: u32 = 3000;
        let mut cache = NotificationCache::new();
        let server = test_server();
        for source in 0..MAX_SOURCES_PER_FILE {
            let diagnostics = (0..PER_SOURCE)
                .map(|n| diagnostic_at(0, &format!("diagnostic-{n}")))
                .collect();
            cache.store_published_diagnostics(
                &server,
                &published(&format!("a{source}.rs")),
                None,
                diagnostics,
            );
        }

        let info = merged(&cache).unwrap();

        assert_eq!(info.diagnostics.len(), PER_SOURCE as usize);
    }

    /// Diagnostics equal in range and message but differing elsewhere are
    /// distinct and both survive the merge.
    #[test]
    fn test_merge_keeps_diagnostics_that_differ_outside_range_and_message() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        let plain = diagnostic_at(1, "same");
        let mut coded = diagnostic_at(1, "same");
        coded.code = Some(lsp_types::Code::String("E1".to_owned()));
        cache.store_published_diagnostics(&server, &published("a1.rs"), None, vec![plain]);
        cache.store_published_diagnostics(&server, &published("a2.rs"), None, vec![coded]);

        assert_eq!(merged(&cache).unwrap().diagnostics.len(), 2);
    }

    #[test]
    fn test_clear_server_diagnostics_leaves_no_dangling_file_index() {
        let mut cache = NotificationCache::new();
        let (a, b) = (ServerId::from_static("a"), ServerId::from_static("b"));
        cache.store_published_diagnostics(&a, &published("a1.rs"), None, vec![]);
        cache.store_published_diagnostics(
            &b,
            &published("main.rs"),
            None,
            vec![diagnostic_at(1, "e")],
        );

        cache.clear_server_diagnostics(&a);

        cache.assert_consistent();
        assert_eq!(cache.files.len(), 1);
        assert!(cache.diagnostics(&file_uri("main.rs")).is_some());
        assert!(cache.diagnostics(&file_uri("a1.rs")).is_none());
    }

    #[derive(Debug, Clone)]
    enum CacheOp {
        Publish {
            server: u8,
            file: u8,
            alias: Option<u8>,
            empty: bool,
        },
        Clear {
            server: u8,
        },
    }

    fn cache_op() -> impl proptest::strategy::Strategy<Value = CacheOp> {
        use proptest::prelude::*;

        prop_oneof![
            4 => (0..3u8, 0..3u8, proptest::option::of(0..3u8), any::<bool>()).prop_map(
                |(server, file, alias, empty)| CacheOp::Publish { server, file, alias, empty }
            ),
            1 => (0..3u8).prop_map(|server| CacheOp::Clear { server }),
        ]
    }

    proptest::proptest! {
        #[test]
        fn cache_indices_stay_consistent_under_random_operations(
            ops in proptest::collection::vec(cache_op(), 0..60)
        ) {
            let mut cache = NotificationCache::new();
            for op in ops {
                match op {
                    CacheOp::Publish { server, file, alias, empty } => {
                        let canonical = file_uri(&format!("f{file}.rs"));
                        let source = alias.map_or_else(
                            || canonical.clone(),
                            |n| file_uri(&format!("alias{n}.rs")),
                        );
                        let diagnostics = if empty { vec![] } else { vec![diagnostic_at(1, "e")] };
                        cache.store_published_diagnostics(
                            &ServerId::new(format!("s{server}")).unwrap(),
                            &PublishedDiagnosticsUri::for_test(source, canonical),
                            None,
                            diagnostics,
                        );
                    }
                    CacheOp::Clear { server } => {
                        cache.clear_server_diagnostics(&ServerId::new(format!("s{server}")).unwrap());
                    }
                }
                cache.assert_consistent();
            }
        }
    }

    fn first_uri() -> Uri {
        Uri::from("file:///first.rs")
    }

    fn error_diagnostic() -> LspDiagnostic {
        LspDiagnostic {
            severity: Some(lsp_types::DiagnosticSeverity::Error),
            message: "broken".to_owned().into(),
            ..LspDiagnostic::default()
        }
    }

    /// Fills the cache with `MAX_DIAGNOSTIC_ENTRIES` entries: `file:///first.rs`
    /// (empty or not, per `first_empty`) then non-empty fillers.
    fn full_cache(first_empty: bool) -> NotificationCache {
        let mut cache = NotificationCache::new();
        let first: Uri = Uri::from("file:///first.rs");
        let diagnostics = if first_empty {
            vec![]
        } else {
            vec![error_diagnostic()]
        };
        cache.store_diagnostics(&test_server(), &first, None, diagnostics);
        for i in 1..MAX_DIAGNOSTIC_ENTRIES {
            let uri: Uri = Uri::from(format!("file:///filler{i}.rs"));
            cache.store_diagnostics(&test_server(), &uri, None, vec![error_diagnostic()]);
        }
        cache
    }

    fn evict_one(cache: &mut NotificationCache) {
        let overflow: Uri = Uri::from("file:///overflow.rs");
        cache.store_diagnostics(&test_server(), &overflow, None, vec![error_diagnostic()]);
    }

    #[test]
    fn test_evicted_empty_entry_is_listen_replayable() {
        let mut cache = full_cache(true);
        assert!(cache.is_listen_replayable(&first_uri()));
        evict_one(&mut cache);
        assert!(!cache.has_diagnostics(&first_uri()));
        assert!(cache.is_listen_replayable(&first_uri()));
        assert!(!cache.is_listen_replayable(&Uri::from("file:///unrelated.rs")));
    }

    fn write_error(cache: &mut NotificationCache, file: &str) -> PushWrite {
        let uri = Uri::from(file);
        cache.write_published_diagnostics(
            &test_server(),
            &PublishedDiagnosticsUri::for_test(uri.clone(), uri),
            None,
            BoundedDiagnostics::new(&Uri::from(file), vec![error_diagnostic()]),
        )
    }

    /// #649: a push that needs room names the file whose entry it evicted.
    #[test]
    fn test_a_push_reports_the_file_it_evicts() {
        let mut cache = full_cache(false);
        let write = write_error(&mut cache, "file:///overflow.rs");
        assert_eq!(write.evicted(), [DiagnosticsKey::of(&first_uri())]);
        assert!(!cache.has_diagnostics(&first_uri()));
    }

    /// #649: replacing a cached entry, or writing below capacity, evicts nothing.
    #[test]
    fn test_a_push_that_needs_no_room_reports_no_eviction() {
        let mut cache = full_cache(false);
        assert_eq!(
            write_error(&mut cache, "file:///first.rs").evicted().len(),
            0
        );
        let mut roomy = NotificationCache::new();
        assert_eq!(write_error(&mut roomy, "file:///a.rs").evicted().len(), 0);
    }

    fn route() -> ServerId {
        test_server()
    }

    /// #666: a clean file whose entry was evicted still reads as published
    /// and clean, not as pending.
    #[test]
    fn test_evicted_clean_entry_reads_as_published() {
        let mut cache = full_cache(true);
        assert!(cache.has_diagnostics(&first_uri()));
        evict_one(&mut cache);
        assert!(!cache.has_diagnostics(&first_uri()));
        assert_eq!(
            cache.availability(&first_uri(), Some(&route())),
            DiagnosticsAvailability::Published
        );
    }

    /// #666: a file whose diagnostics were evicted reads as evicted: what the
    /// server said is unknown, which is not the same as nothing published.
    #[test]
    fn test_evicted_non_empty_entry_reads_as_evicted() {
        let mut cache = full_cache(false);
        evict_one(&mut cache);
        assert_eq!(
            cache.availability(&first_uri(), Some(&route())),
            DiagnosticsAvailability::Evicted
        );
    }

    #[test]
    fn test_unpublished_file_reads_as_pending_even_next_to_evictions() {
        let mut cache = full_cache(false);
        evict_one(&mut cache);
        let unseen = Uri::from("file:///never-published.rs");
        assert_eq!(
            cache.availability(&unseen, Some(&route())),
            DiagnosticsAvailability::Pending
        );
        assert_eq!(
            cache.availability(&unseen, None),
            DiagnosticsAvailability::Pending
        );
    }

    /// #666: a respawn forgets what was evicted along with the diagnostics, so
    /// the file reads as pending again until the replacement publishes.
    #[test]
    fn test_clearing_a_server_forgets_its_eviction_marks() {
        let mut cache = full_cache(false);
        evict_one(&mut cache);
        drop(cache.clear_server_diagnostics(&route()));
        assert_eq!(
            cache.availability(&first_uri(), Some(&route())),
            DiagnosticsAvailability::Pending
        );
    }

    #[test]
    fn test_a_new_publish_replaces_the_mark_of_its_file() {
        let mut cache = full_cache(true);
        evict_one(&mut cache);
        let first: Uri = Uri::from("file:///first.rs");
        cache.store_diagnostics(&test_server(), &first, None, vec![error_diagnostic()]);
        assert_eq!(
            cache.availability(&first_uri(), None),
            DiagnosticsAvailability::Published
        );
        assert!(
            cache
                .eviction_marks
                .content(&DiagnosticsKey::of(&first))
                .is_none()
        );
    }

    /// Lost content is never downgraded to clean by a later clean eviction of
    /// the same file.
    #[test]
    fn test_lost_content_survives_a_later_clean_eviction_of_the_file() {
        let mut marks = EvictionMarks::default();
        let file = DiagnosticsKey::of(&first_uri());
        marks.record(file.clone(), route(), EvictedContent::Lost);
        marks.record(file.clone(), route(), EvictedContent::Clean);
        assert_eq!(marks.content(&file), Some(EvictedContent::Lost));
    }

    fn mark_files(marks: &mut EvictionMarks, owner: &ServerId, prefix: &str, count: usize) {
        for i in 0..count {
            let file = DiagnosticsKey::of(&Uri::from(format!("file:///{prefix}{i}.rs").as_str()));
            marks.record(file, owner.clone(), EvictedContent::Clean);
        }
    }

    /// #867: a server filling its cap, then another recording, loses nothing.
    #[test]
    fn test_marks_of_another_server_do_not_displace_a_full_owner() {
        let (a, b) = (route(), ServerId::from_static("other-server"));
        let mut marks = EvictionMarks::default();
        mark_files(&mut marks, &a, "a", MAX_EVICTION_MARKS);
        mark_files(&mut marks, &b, "b", 1);
        assert_eq!(marks.by_file.len(), MAX_EVICTION_MARKS + 1);
        assert!(!marks.has_overflowed(&a));
        assert!(!marks.has_overflowed(&b));
        assert!(
            marks
                .content(&DiagnosticsKey::of(&Uri::from("file:///a0.rs")))
                .is_some()
        );
    }

    /// #867: exceeding its own cap drops the owner's oldest and flags only it.
    #[test]
    fn test_owner_exceeding_its_cap_drops_its_own_oldest_and_flags_only_itself() {
        let (a, b) = (route(), ServerId::from_static("other-server"));
        let mut marks = EvictionMarks::default();
        mark_files(&mut marks, &b, "b", 1);
        mark_files(&mut marks, &a, "a", MAX_EVICTION_MARKS + 1);
        assert!(marks.has_overflowed(&a));
        assert!(!marks.has_overflowed(&b));
        assert!(
            marks
                .content(&DiagnosticsKey::of(&Uri::from("file:///a0.rs")))
                .is_none()
        );
        assert!(
            marks
                .content(&DiagnosticsKey::of(&Uri::from("file:///a1.rs")))
                .is_some()
        );
        assert!(
            marks
                .content(&DiagnosticsKey::of(&Uri::from("file:///b0.rs")))
                .is_some()
        );
        assert_eq!(
            marks.order.get(&a).map(BTreeMap::len),
            Some(MAX_EVICTION_MARKS)
        );
    }

    /// #867: forgetting a server or a file keeps the per-owner order exact.
    #[test]
    fn test_forgetting_marks_keeps_per_owner_order_consistent() {
        let (a, b) = (route(), ServerId::from_static("other-server"));
        let mut marks = EvictionMarks::default();
        mark_files(&mut marks, &a, "a", 2);
        mark_files(&mut marks, &b, "b", 1);
        marks.forget_file(&DiagnosticsKey::of(&Uri::from("file:///b0.rs")));
        assert!(!marks.order.contains_key(&b));
        marks.forget_server(&a);
        assert!(marks.by_file.is_empty() && marks.order.is_empty());
    }

    fn newest_mark_of(marks: &EvictionMarks, owner: &ServerId) -> Option<DiagnosticsKey> {
        marks
            .order
            .get(owner)?
            .last_key_value()
            .map(|(_, file)| file.clone())
    }

    /// #867: re-recording a file at the cap neither overflows nor grows.
    #[test]
    fn test_rerecording_a_file_at_the_cap_does_not_overflow() {
        let a = route();
        let mut marks = EvictionMarks::default();
        mark_files(&mut marks, &a, "a", MAX_EVICTION_MARKS);
        let first = DiagnosticsKey::of(&Uri::from("file:///a0.rs"));
        marks.record(first.clone(), a.clone(), EvictedContent::Clean);
        assert!(!marks.has_overflowed(&a));
        assert_eq!(marks.by_file.len(), MAX_EVICTION_MARKS);
        assert_eq!(newest_mark_of(&marks, &a), Some(first));
    }

    /// #867: the server that records a file last owns its mark.
    #[test]
    fn test_recording_a_file_again_moves_its_mark_to_the_new_owner() {
        let (a, b) = (route(), ServerId::from_static("other-server"));
        let mut marks = EvictionMarks::default();
        let file = DiagnosticsKey::of(&first_uri());
        marks.record(file.clone(), a.clone(), EvictedContent::Lost);
        marks.record(file.clone(), b.clone(), EvictedContent::Clean);
        assert!(!marks.order.contains_key(&a));
        assert_eq!(newest_mark_of(&marks, &b), Some(file.clone()));
        assert_eq!(marks.by_file.get(&file).map(|mark| &mark.owner), Some(&b));
        assert_eq!(marks.content(&file), Some(EvictedContent::Lost));
    }

    /// #867: forgetting one server keeps the other's marks and overflow.
    #[test]
    fn test_forgetting_a_server_keeps_the_overflow_and_marks_of_another() {
        let (a, b) = (route(), ServerId::from_static("other-server"));
        let mut marks = EvictionMarks::default();
        mark_files(&mut marks, &a, "a", MAX_EVICTION_MARKS + 1);
        mark_files(&mut marks, &b, "b", MAX_EVICTION_MARKS + 1);
        marks.forget_server(&a);
        assert!(!marks.has_overflowed(&a));
        assert!(marks.has_overflowed(&b));
        assert_eq!(marks.by_file.len(), MAX_EVICTION_MARKS);
        assert_eq!(
            marks.order.get(&b).map(BTreeMap::len),
            Some(MAX_EVICTION_MARKS)
        );
    }

    /// #867: one server's overflow does not change how another's files read.
    #[test]
    fn test_overflow_of_one_server_leaves_another_servers_files_pending() {
        let (a, b) = (route(), ServerId::from_static("other-server"));
        let mut cache = NotificationCache::new();
        mark_files(&mut cache.eviction_marks, &a, "a", MAX_EVICTION_MARKS + 1);
        let unseen = Uri::from("file:///never-published.rs");
        assert_eq!(
            cache.availability(&unseen, Some(&a)),
            DiagnosticsAvailability::Evicted
        );
        assert_eq!(
            cache.availability(&unseen, Some(&b)),
            DiagnosticsAvailability::Pending
        );
    }

    fn overflowed_after_churn() -> NotificationCache {
        let mut cache = full_cache(false);
        for i in 0..=MAX_EVICTION_MARKS {
            drop(write_error(&mut cache, &format!("file:///churn{i}.rs")));
        }
        assert!(cache.eviction_marks.has_overflowed(&route()));
        cache
    }

    /// #680: the overflow ends with the owner's next accepted push, so a file
    /// forgotten earlier reads as pending again.
    #[test]
    fn test_overflow_ends_with_the_owners_next_accepted_push() {
        let mut cache = NotificationCache::new();
        cache.eviction_marks.overflowed.insert(route());
        let unseen = Uri::from("file:///never-published.rs");
        assert_eq!(
            cache.availability(&unseen, Some(&route())),
            DiagnosticsAvailability::Evicted
        );

        drop(write_error(&mut cache, "file:///fresh.rs"));

        assert!(!cache.eviction_marks.has_overflowed(&route()));
        assert_eq!(
            cache.availability(&unseen, Some(&route())),
            DiagnosticsAvailability::Pending
        );
    }

    /// #680: a pull is a write too, and another server's write leaves the
    /// overflow alone.
    #[test]
    fn test_overflow_ends_with_the_owners_next_accepted_pull_only() {
        let mut cache = NotificationCache::new();
        cache.eviction_marks.overflowed.insert(route());
        let other = ServerId::from_static("other-server");
        cache.store_pulled_for_test(&other, &Uri::from("file:///other.rs"), Vec::new());
        assert!(cache.eviction_marks.has_overflowed(&route()));

        cache.store_pulled_for_test(&route(), &Uri::from("file:///pulled.rs"), Vec::new());
        assert!(!cache.eviction_marks.has_overflowed(&route()));
    }

    /// #680: the clear runs before the write's own evictions, so a write that
    /// evicts into full marks leaves the server overflowed, and one that needs
    /// no room ends it.
    #[test]
    fn test_overflow_clear_precedes_the_evictions_of_the_same_write() {
        let mut cache = overflowed_after_churn();
        drop(write_error(&mut cache, "file:///another-new.rs"));
        assert!(cache.eviction_marks.has_overflowed(&route()));

        drop(write_error(&mut cache, "file:///another-new.rs"));
        assert!(!cache.eviction_marks.has_overflowed(&route()));
        cache.assert_consistent();
    }

    /// #666 eviction pressure: once more files were evicted than the marks
    /// remember, a file without a mark is reported as possibly evicted for the
    /// server that lost marks, and still as pending for any other route.
    #[test]
    fn test_overflowing_the_marks_makes_unmarked_files_read_as_evicted_for_that_server() {
        let mut cache = full_cache(false);
        for i in 0..=MAX_EVICTION_MARKS {
            drop(write_error(&mut cache, &format!("file:///churn{i}.rs")));
        }
        assert!(cache.eviction_marks.has_overflowed(&route()));
        assert!(cache.eviction_marks.by_file.len() <= MAX_EVICTION_MARKS);
        cache.assert_consistent();

        assert_eq!(
            cache.availability(&first_uri(), Some(&route())),
            DiagnosticsAvailability::Evicted,
            "its mark was the oldest, forgotten"
        );
        let unseen = Uri::from("file:///never-published.rs");
        assert_eq!(
            cache.availability(&unseen, Some(&route())),
            DiagnosticsAvailability::Evicted
        );
        assert_eq!(
            cache.availability(&unseen, Some(&ServerId::from_static("other"))),
            DiagnosticsAvailability::Pending
        );

        drop(cache.clear_server_diagnostics(&route()));
        assert_eq!(
            cache.availability(&unseen, Some(&route())),
            DiagnosticsAvailability::Pending
        );
    }

    #[test]
    fn test_evicted_non_empty_entry_is_not_replayable() {
        let mut cache = full_cache(false);
        evict_one(&mut cache);
        assert!(!cache.has_diagnostics(&first_uri()));
        assert!(!cache.is_listen_replayable(&first_uri()));
    }

    #[test]
    fn test_recached_entry_leaves_the_replay_ring_view() {
        let mut cache = full_cache(true);
        evict_one(&mut cache);
        let first: Uri = Uri::from("file:///first.rs");
        cache.store_diagnostics(&test_server(), &first, None, vec![error_diagnostic()]);
        assert!(cache.has_diagnostics(&first_uri()));
        assert!(!cache.was_recently_evicted(&first_uri(), std::time::Instant::now()));
    }

    #[test]
    fn test_eviction_replay_expires_after_the_window() {
        let mut cache = NotificationCache::new();
        let now = std::time::Instant::now();
        let gone = Uri::from("file:///gone.rs");
        cache.record_empty_eviction(DiagnosticsKey::of(&gone), now);
        assert!(cache.was_recently_evicted(&gone, now + EVICTION_REPLAY_WINDOW));
        assert!(!cache.was_recently_evicted(
            &gone,
            now + EVICTION_REPLAY_WINDOW + std::time::Duration::from_secs(1)
        ));
    }

    #[test]
    fn test_eviction_record_is_bounded_and_keeps_the_newest() {
        let mut cache = NotificationCache::new();
        let now = std::time::Instant::now();
        for i in 0..MAX_RECENT_EVICTIONS + 44 {
            let gone = Uri::from(format!("file:///gone{i}.rs"));
            cache.record_empty_eviction(
                DiagnosticsKey::of(&gone),
                now + std::time::Duration::from_millis(u64::try_from(i).unwrap()),
            );
        }
        assert_eq!(cache.recent_evictions.len(), MAX_RECENT_EVICTIONS);
        let at = now + std::time::Duration::from_secs(1);
        assert!(!cache.was_recently_evicted(&Uri::from("file:///gone0.rs"), at));
        assert!(!cache.was_recently_evicted(&Uri::from("file:///gone43.rs"), at));
        assert!(cache.was_recently_evicted(&Uri::from("file:///gone44.rs"), at));
        let newest = MAX_RECENT_EVICTIONS + 43;
        assert!(cache.was_recently_evicted(&Uri::from(format!("file:///gone{newest}.rs")), at));
    }

    #[test]
    fn test_clearing_a_full_cache_keeps_every_empty_clear_replayable() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        let uris: Vec<Uri> = (0..MAX_DIAGNOSTIC_ENTRIES)
            .map(|i| Uri::from(format!("file:///clean{i}.rs")))
            .collect();
        for uri in &uris {
            cache.store_diagnostics(&server, uri, None, vec![]);
        }

        cache.clear_server_diagnostics(&server);

        assert!(uris.iter().all(|uri| cache.is_listen_replayable(uri)));
    }

    #[test]
    fn test_eviction_order_stays_within_twice_the_record_under_churn() {
        let mut cache = NotificationCache::new();
        let now = std::time::Instant::now();
        let keys: Vec<DiagnosticsKey> = (0..3)
            .map(|i| DiagnosticsKey::of(&Uri::from(format!("file:///hot{i}.rs"))))
            .collect();
        for tick in 0..10_000u64 {
            let key = keys[usize::try_from(tick % 3).unwrap()].clone();
            cache.record_empty_eviction(key, now + std::time::Duration::from_micros(tick));
            let record = &cache.recent_evictions;
            assert!(record.at.len() <= MAX_RECENT_EVICTIONS);
            assert!(record.order.len() <= 2 * record.at.len());
        }
        assert_eq!(cache.recent_evictions.len(), 3);
    }

    #[test]
    fn test_eviction_record_stays_bounded_under_churn_past_the_cap() {
        const KEYS: usize = MAX_RECENT_EVICTIONS + 300;
        let mut cache = NotificationCache::new();
        let now = std::time::Instant::now();
        let keys: Vec<DiagnosticsKey> = (0..KEYS)
            .map(|i| DiagnosticsKey::of(&Uri::from(format!("file:///churn{i}.rs"))))
            .collect();
        for tick in 0..KEYS * 8 {
            let key = keys[tick % KEYS].clone();
            let at = now + std::time::Duration::from_micros(u64::try_from(tick).unwrap());
            cache.record_empty_eviction(key, at);
            let record = &cache.recent_evictions;
            assert!(record.at.len() <= MAX_RECENT_EVICTIONS);
            assert!(record.order.len() <= 2 * record.at.len() + 1);
        }
        assert_eq!(cache.recent_evictions.len(), MAX_RECENT_EVICTIONS);
    }

    #[test]
    fn test_compaction_keeps_the_oldest_first_expiry_order() {
        let mut record = EvictionRecord::default();
        let now = std::time::Instant::now();
        let a = DiagnosticsKey::of(&Uri::from("file:///a.rs"));
        let b = DiagnosticsKey::of(&Uri::from("file:///b.rs"));
        record.record(a.clone(), now);
        record.record(b.clone(), now + std::time::Duration::from_secs(1));
        record.record(a.clone(), now + std::time::Duration::from_secs(2));
        record.record(b.clone(), now + std::time::Duration::from_secs(3));
        record.compact();
        let order: Vec<_> = record.order.iter().map(|(key, _)| key.clone()).collect();
        assert_eq!(order, vec![a, b]);
    }

    #[test]
    fn test_eviction_record_overflow_warns_once_per_window() {
        use tracing_subscriber::layer::SubscriberExt as _;

        let mut record = EvictionRecord::default();
        let now = std::time::Instant::now();
        let captured = CapturedLogs::default();
        let subscriber = tracing_subscriber::registry().with(captured.clone());
        let guard = tracing::subscriber::set_default(subscriber);
        for i in 0..MAX_RECENT_EVICTIONS + 10 {
            let key = DiagnosticsKey::of(&Uri::from(format!("file:///gone{i}.rs")));
            record.record(
                key,
                now + std::time::Duration::from_millis(u64::try_from(i).unwrap()),
            );
        }
        drop(guard);

        let warnings = captured
            .messages()
            .iter()
            .filter(|m| m.contains("diagnostics clears evicted"))
            .count();
        assert_eq!(warnings, 1);
    }

    #[test]
    fn test_eviction_record_deduplicates_and_prunes_expired_entries() {
        let mut cache = NotificationCache::new();
        let now = std::time::Instant::now();
        let a = DiagnosticsKey::of(&Uri::from("file:///a.rs"));
        cache.record_empty_eviction(a.clone(), now);
        cache.record_empty_eviction(a, now);
        assert_eq!(cache.recent_evictions.len(), 1);
        let later = now + EVICTION_REPLAY_WINDOW + std::time::Duration::from_secs(1);
        cache.record_empty_eviction(DiagnosticsKey::of(&Uri::from("file:///b.rs")), later);
        assert_eq!(cache.recent_evictions.len(), 1);
    }

    #[test]
    fn test_alias_eviction_of_an_empty_entry_is_recorded() {
        let mut cache = NotificationCache::new();
        let server = test_server();
        for n in 0..MAX_SOURCES_PER_FILE {
            cache.store_published_diagnostics(
                &server,
                &published(&format!("a{n}.rs")),
                None,
                vec![],
            );
        }
        assert!(cache.recent_evictions.is_empty());

        cache.store_published_diagnostics(
            &server,
            &PublishedDiagnosticsUri::for_test(file_uri("main.rs"), file_uri("main.rs")),
            None,
            vec![diagnostic_at(1, "e")],
        );

        assert!(cache.diagnostics(&file_uri("a0.rs")).is_none());
        assert_eq!(cache.recent_evictions.len(), 1);
        assert!(cache.is_listen_replayable(&file_uri("main.rs")));
    }

    #[test]
    fn test_clearing_a_server_records_its_empty_entries() {
        let mut cache = NotificationCache::new();
        let empty = file_uri("empty.rs");
        let broken = file_uri("broken.rs");
        cache.store_diagnostics(&test_server(), &empty, None, vec![]);
        cache.store_diagnostics(&test_server(), &broken, None, vec![error_diagnostic()]);

        let cleared = cache.clear_server_diagnostics(&test_server());

        assert_eq!(cleared.len(), 2);
        assert!(cache.is_listen_replayable(&empty));
        assert!(!cache.is_listen_replayable(&broken));
    }
}
