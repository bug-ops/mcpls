//! Opt-in enclosing-symbol context for locations and diagnostics.
//!
//! Callers that pass [`ResultContext::EnclosingSymbol`] get, per item, the
//! innermost symbol of the item's file that contains it. The default
//! ([`ResultContext::None`]) issues no extra request and adds no field, so
//! existing output stays byte-identical. The location tools additionally
//! accept [`LocationContext::SymbolSource`], which reuses this pass to cut
//! each item's source text (see [`super::source`]).

use std::cmp::Reverse;
use std::collections::HashMap;
use std::ops::Deref;
use std::time::Duration;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use super::Translator;
use super::dto::{
    Diagnostic, Location, LocationUri, Position2D, PositionDegradation, Range, Symbol,
};
use super::navigation::NormalizedLocation;
use super::routing::{FileLocalCapability, IndexingGate};
use super::source::{
    NavigationLocation, SourceFile, SourceOutcome, SourcePass, SourceSkipReason, SpanRule,
};
use super::symbols::{DocumentSymbolTree, FetchedSymbols, FlatSymbol, symbol_tree};
use crate::config::DocumentLimit;
use crate::error::Error;
use crate::redaction::{Redactions, ServerText};

/// Upper bound on the number of distinct files one call enriches.
const MAX_ENRICHED_FILES: usize = 16;

/// Overall time budget for the `documentSymbol` lookups of one call, so a
/// slow server cannot multiply the call's latency by the file cap.
const ENRICHMENT_DEADLINE: Duration = Duration::from_secs(30);

/// Extra context a tool can attach to each returned item.
///
/// Only tools whose input schema declares `context` act on it.
///
/// # Examples
///
/// ```
/// use mcpls_core::bridge::ResultContext;
///
/// assert_eq!(ResultContext::default(), ResultContext::None);
/// let parsed: ResultContext = serde_json::from_str("\"enclosing_symbol\"").unwrap();
/// assert_eq!(parsed, ResultContext::EnclosingSymbol);
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResultContext {
    /// Return the plain result with no extra lookups.
    #[default]
    None,
    /// Attach the innermost enclosing symbol to each item, one documentSymbol request per file.
    ///
    /// The symbol carries its name path, kind and range; requests are capped per call.
    EnclosingSymbol,
}

/// What extra to attach to each returned location.
///
/// Superset of [`ResultContext`] for the location tools: additionally accepts
/// `symbol_source`.
///
/// # Examples
///
/// ```
/// use mcpls_core::bridge::LocationContext;
///
/// assert_eq!(LocationContext::default(), LocationContext::None);
/// let parsed: LocationContext = serde_json::from_str("\"symbol_source\"").unwrap();
/// assert_eq!(parsed, LocationContext::SymbolSource);
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum LocationContext {
    /// Return the plain result with no extra lookups.
    #[default]
    None,
    /// Attach the innermost enclosing symbol to each location.
    EnclosingSymbol,
    /// Attach the source text of the symbol each location resolves to.
    SymbolSource,
}

/// How much ancestry an [`EnclosingSymbol`] name path carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SymbolFidelity {
    /// Built from the server's `DocumentSymbol` ancestor chain: complete.
    Hierarchical,
    /// Built from a flat `SymbolInformation` list: at most one container
    /// segment from `containerName`, so ancestors may be missing.
    Flat,
}

/// The innermost symbol containing an item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnclosingSymbol {
    /// Symbol names from the outermost ancestor down to the symbol itself.
    pub name_path: Vec<String>,
    /// LSP numeric symbol kind, as document symbols report it (usable as a `kind_filter`).
    pub kind: u32,
    /// Range of the symbol (1-based).
    pub range: Range,
    /// How complete `name_path` is.
    pub fidelity: SymbolFidelity,
}

/// Why an item's enclosing symbol was not looked up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum NotComputedReason {
    /// The call already enriched the maximum number of distinct files.
    FileCap,
    /// The file is outside every workspace root, so it is not opened.
    OutOfWorkspace,
    /// The document tracker is at its limit and could not open the file.
    TrackerLimit,
    /// The call's overall enrichment time budget was spent.
    Deadline,
}

/// Why a lookup was attempted but yielded no symbol tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum UnavailableReason {
    /// The routed server does not advertise `documentSymbolProvider`.
    CapabilityAbsent,
    /// The `documentSymbol` request or file open failed.
    RequestFailed,
    /// The `documentSymbol` request timed out.
    TimedOut,
}

/// What is known about the enclosing symbol of one item.
///
/// `top_level` means the file's symbols were read and none contains the
/// item. `not_computed` and `unavailable` mean nothing is known and must
/// never be read as top level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum EnclosingSymbolOutcome {
    /// The innermost containing symbol.
    Resolved(EnclosingSymbol),
    /// No symbol of the file contains the item.
    TopLevel,
    /// The lookup was skipped.
    NotComputed {
        /// Why it was skipped.
        reason: NotComputedReason,
    },
    /// The lookup was attempted and failed.
    Unavailable {
        /// Why it failed.
        reason: UnavailableReason,
    },
}

/// Result-level statement about how complete the enrichment is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnrichmentSummary {
    /// Distinct files whose symbol tree was obtained.
    pub files_enriched: usize,
    /// Distinct files for which no symbol tree was obtained, for any reason.
    pub files_skipped: usize,
    /// Whether the file cap or the time budget skipped some files, so a
    /// retry with fewer items may enrich more.
    pub cut_short: bool,
}

/// An item optionally carrying its enclosing symbol.
///
/// Serializes as the item's own fields with `enclosing_symbol` alongside, so
/// the default output of a tool is unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "Contextual{T}")]
pub struct Contextual<T> {
    /// The item itself.
    #[serde(flatten)]
    pub inner: T,
    /// Present only when `context: "enclosing_symbol"` was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "EnclosingSymbolOutcome")]
    pub enclosing_symbol: Option<EnclosingSymbolOutcome>,
}

/// A location optionally carrying its enclosing symbol and source text.
pub type ContextualLocation = Contextual<NavigationLocation>;

/// A [`Diagnostic`] optionally carrying its enclosing symbol.
pub type ContextualDiagnostic = Contextual<Diagnostic>;

impl<T> From<T> for Contextual<T> {
    fn from(inner: T) -> Self {
        Self {
            inner,
            enclosing_symbol: None,
        }
    }
}

impl<T> Deref for Contextual<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.inner
    }
}

/// Items after the optional enrichment pass.
pub(super) struct Contextualized<T> {
    pub(super) items: Vec<Contextual<T>>,
    pub(super) enrichment: Option<EnrichmentSummary>,
    pub(super) positions_degraded: Option<PositionDegradation>,
}

impl<T> Contextualized<T> {
    /// Folds in the degradation the items' own normalization already found.
    fn with_input_degradation(mut self, degraded: Option<PositionDegradation>) -> Self {
        self.positions_degraded = degraded.max(self.positions_degraded);
        self
    }
}

/// Number of distinct files one call may enrich: 16 when the tracker limit is
/// disabled, else a quarter of the limit clamped to `1..=16`, so one
/// call cannot evict most of the documents other handlers depend on.
pub(super) fn enrichment_file_cap(max_documents: DocumentLimit) -> usize {
    max_documents.get().map_or(MAX_ENRICHED_FILES, |max| {
        (max.get() / 4).clamp(1, MAX_ENRICHED_FILES)
    })
}

/// How strictly a symbol must contain an item to enclose it.
#[derive(Debug, Clone, Copy)]
pub(super) enum Containment {
    /// The symbol contains the whole item range.
    Whole,
    /// The symbol contains the item's start; used when none contains it whole.
    Start,
}

impl Containment {
    pub(super) fn admits(self, symbol: &Range, item: &Range) -> bool {
        let starts_inside = symbol.start <= item.start;
        match self {
            Self::Whole => starts_inside && item.end <= symbol.end,
            Self::Start => starts_inside && item.start <= symbol.end,
        }
    }
}

const CONTAINMENT_RULES: [Containment; 2] = [Containment::Whole, Containment::Start];

/// Which of several siblings admitting an item is the innermost: the latest
/// start, then the earliest end, then the name and kind, so the choice does
/// not depend on the server's sibling order.
fn sibling_order(symbol: &Symbol) -> impl Ord + '_ {
    (
        symbol.range.start,
        Reverse(symbol.range.end),
        Reverse(symbol.name.as_str()),
        Reverse(symbol.kind),
    )
}

/// Most sibling symbols one call examines while resolving its items, so a
/// level of tens of thousands of symbols cannot make the call cost
/// `items x symbols`.
const MAX_RESOLVE_STEPS: usize = 4_000_000;

/// Most segments of one `name_path`: the outermost, [`ELIDED_SEGMENT`] and the
/// innermost [`INNERMOST_SEGMENTS`].
const MAX_NAME_PATH_SEGMENTS: usize = 8;

const INNERMOST_SEGMENTS: usize = MAX_NAME_PATH_SEGMENTS - 2;

/// Stands for the segments left out of a deeper `name_path`.
const ELIDED_SEGMENT: &str = "\u{2026}";

/// Most `name_path` bytes one call returns before later items keep only their
/// innermost name, so deep nesting cannot multiply by the item count.
const MAX_NAME_PATH_BYTES_PER_CALL: usize = 1024 * 1024;

/// `path` with its middle replaced by [`ELIDED_SEGMENT`] when too deep.
fn elided(mut path: Vec<&str>) -> Vec<String> {
    if path.len() > MAX_NAME_PATH_SEGMENTS {
        let innermost = path.len().saturating_sub(INNERMOST_SEGMENTS);
        path.splice(1..innermost, [ELIDED_SEGMENT]);
    }
    path.into_iter().map(str::to_owned).collect()
}

/// The `name_path` bytes one call may still return.
#[derive(Debug)]
struct NamePathBudget {
    remaining: usize,
    /// Whether any path lost segments, which the summary reports as
    /// `cut_short` so a cut path does not read as a top-level symbol.
    cut: bool,
}

impl NamePathBudget {
    const fn new(remaining: usize) -> Self {
        Self {
            remaining,
            cut: false,
        }
    }

    /// Charges the path of `outcome`, cutting it to its innermost name once
    /// the budget does not cover it. Called in item order.
    fn apply(&mut self, outcome: &mut EnclosingSymbolOutcome) {
        let EnclosingSymbolOutcome::Resolved(symbol) = outcome else {
            return;
        };
        let bytes = symbol.name_path.iter().map(String::len).sum();
        if let Some(left) = self.remaining.checked_sub(bytes) {
            self.remaining = left;
        } else {
            self.remaining = 0;
            let outer = symbol.name_path.len().saturating_sub(1);
            self.cut |= outer > 0;
            symbol.name_path.drain(..outer);
        }
    }
}

/// No step of a [`StepBudget`] is left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BudgetExhausted;

/// The sibling symbols one call may still examine.
#[derive(Debug)]
pub(super) struct StepBudget(usize);

impl StepBudget {
    pub(super) const fn new() -> Self {
        Self(MAX_RESOLVE_STEPS)
    }

    /// Takes one step, or reports that none are left.
    const fn step(&mut self) -> Result<(), BudgetExhausted> {
        match self.0.checked_sub(1) {
            Some(left) => {
                self.0 = left;
                Ok(())
            }
            None => Err(BudgetExhausted),
        }
    }
}

/// One symbol of a level, indexed for position lookups.
#[derive(Debug)]
struct IndexedSymbol<'t> {
    symbol: &'t Symbol,
    /// The `containerName` of a flat symbol.
    container: Option<&'t str>,
    /// The latest range end among this and all earlier entries of the level.
    max_end: Position2D,
    children: Vec<Self>,
}

/// A level sorted by [`sibling_order`], so the innermost admitting sibling is
/// the last admitting one.
fn index_level<'t>(mut symbols: Vec<(&'t Symbol, Option<&'t str>)>) -> Vec<IndexedSymbol<'t>> {
    symbols.sort_by(|(a, _), (b, _)| sibling_order(a).cmp(&sibling_order(b)));
    let mut max_end: Option<Position2D> = None;
    symbols
        .into_iter()
        .map(|(symbol, container)| {
            let end = max_end.map_or(symbol.range.end, |seen| seen.max(symbol.range.end));
            max_end = Some(end);
            let children = symbol.children.as_deref().unwrap_or_default();
            IndexedSymbol {
                symbol,
                container,
                max_end: end,
                children: index_level(children.iter().map(|child| (child, None)).collect()),
            }
        })
        .collect()
}

/// The innermost sibling of `level` admitting `item` under `rule`, or `None`
/// when no sibling does.
fn innermost_sibling<'s, 't>(
    level: &'s [IndexedSymbol<'t>],
    item: &Range,
    rule: Containment,
    budget: &mut StepBudget,
) -> Result<Option<&'s IndexedSymbol<'t>>, BudgetExhausted> {
    let needed_end = match rule {
        Containment::Whole => item.end,
        Containment::Start => item.start,
    };
    let started = level.partition_point(|entry| entry.symbol.range.start <= item.start);
    for entry in level.get(..started).unwrap_or_default().iter().rev() {
        if entry.max_end < needed_end {
            break;
        }
        budget.step()?;
        if rule.admits(&entry.symbol.range, item) {
            return Ok(Some(entry));
        }
    }
    Ok(None)
}

/// A file's symbol tree, indexed once so each item costs a few binary
/// searches rather than a scan of every sibling.
#[derive(Debug)]
pub(super) struct SymbolIndex<'t> {
    top: Vec<IndexedSymbol<'t>>,
    fidelity: SymbolFidelity,
}

impl<'t> SymbolIndex<'t> {
    pub(super) fn new(tree: &'t DocumentSymbolTree) -> Self {
        match tree {
            DocumentSymbolTree::Hierarchical(symbols) => Self::hierarchical(symbols),
            DocumentSymbolTree::Flat(symbols) => Self::flat(symbols),
        }
    }

    fn hierarchical(symbols: &'t [Symbol]) -> Self {
        Self {
            top: index_level(symbols.iter().map(|symbol| (symbol, None)).collect()),
            fidelity: SymbolFidelity::Hierarchical,
        }
    }

    fn flat(symbols: &'t [FlatSymbol]) -> Self {
        Self {
            top: index_level(
                symbols
                    .iter()
                    .map(|flat| (&flat.symbol, flat.container_name.as_deref()))
                    .collect(),
            ),
            fidelity: SymbolFidelity::Flat,
        }
    }

    /// The chain of symbols enclosing `item`: the innermost admitting sibling
    /// at each level, preferring symbols that contain the whole item. `None`
    /// when `budget` ran out.
    pub(super) fn locate(&self, item: &Range, budget: &mut StepBudget) -> Option<Located<'_, 't>> {
        for rule in CONTAINMENT_RULES {
            let mut path = Vec::new();
            let mut level = self.top.as_slice();
            while let Some(entry) = innermost_sibling(level, item, rule, budget).ok()? {
                path.push(entry);
                level = &entry.children;
            }
            if !path.is_empty() {
                return Some(Located {
                    path,
                    rule,
                    fidelity: self.fidelity,
                });
            }
        }
        Some(Located {
            path: Vec::new(),
            rule: Containment::Start,
            fidelity: self.fidelity,
        })
    }
}

/// The symbols enclosing one item, outermost first.
#[derive(Debug)]
pub(super) struct Located<'s, 't> {
    path: Vec<&'s IndexedSymbol<'t>>,
    rule: Containment,
    fidelity: SymbolFidelity,
}

impl Located<'_, '_> {
    pub(super) fn outcome(&self) -> EnclosingSymbolOutcome {
        let Some(innermost) = self.path.last() else {
            return EnclosingSymbolOutcome::TopLevel;
        };
        let container = innermost.container.filter(|name| !name.is_empty());
        EnclosingSymbolOutcome::Resolved(EnclosingSymbol {
            name_path: elided(
                container
                    .into_iter()
                    .chain(self.path.iter().map(|entry| entry.symbol.name.as_str()))
                    .collect(),
            ),
            kind: innermost.symbol.kind,
            range: innermost.symbol.range,
            fidelity: self.fidelity,
        })
    }

    /// The `range` of the innermost enclosing symbol, if any.
    pub(super) fn enclosing_range(&self) -> Option<Range> {
        self.path.last().map(|entry| entry.symbol.range)
    }

    /// The `range` of the innermost hierarchical symbol whose
    /// `selection_range` contains `item`, along the chain of symbols that
    /// contain it whole; a flat symbol list never matches.
    pub(super) fn definition_span(&self, item: &Range) -> Option<Range> {
        if !matches!(
            (self.fidelity, self.rule),
            (SymbolFidelity::Hierarchical, Containment::Whole)
        ) {
            return None;
        }
        self.path
            .iter()
            .rev()
            .find(|entry| Containment::Whole.admits(&entry.symbol.selection_range, item))
            .map(|entry| entry.symbol.range)
    }
}

#[cfg(test)]
fn resolved_in(index: &SymbolIndex<'_>, item: &Range) -> Option<EnclosingSymbol> {
    match index.locate(item, &mut StepBudget::new())?.outcome() {
        EnclosingSymbolOutcome::Resolved(symbol) => Some(symbol),
        _ => None,
    }
}

#[cfg(test)]
pub(super) fn innermost_hierarchical(symbols: &[Symbol], item: &Range) -> Option<EnclosingSymbol> {
    resolved_in(&SymbolIndex::hierarchical(symbols), item)
}

#[cfg(test)]
pub(super) fn innermost_flat(symbols: &[FlatSymbol], item: &Range) -> Option<EnclosingSymbol> {
    resolved_in(&SymbolIndex::flat(symbols), item)
}

/// An item to resolve: the URI of its file and its normalized range.
pub(super) struct Hit<'a> {
    pub(super) uri: &'a lsp_types::Uri,
    pub(super) range: &'a Range,
    /// The link target range of a go-to answer, when the source pass needs it.
    pub(super) target_range: Option<Range>,
}

/// What one file contributed to a call's enrichment.
enum FileResolution {
    Resolved,
    Skipped(EnclosingSymbolOutcome),
}

/// The state shared by the file lookups of one call.
struct Pass<'a> {
    hits: &'a [Hit<'a>],
    cap: usize,
    started: Instant,
    attempted: usize,
    positions_degraded: Option<PositionDegradation>,
    steps: StepBudget,
    /// Whether the step budget skipped any item.
    steps_spent: bool,
    source: Option<SourcePass<'a>>,
    /// The enclosing symbol of each hit whose file was read.
    outcomes: Vec<Option<EnclosingSymbolOutcome>>,
}

impl Pass<'_> {
    /// Resolves every hit of `uri` against its `tree`.
    fn fill_file(
        &mut self,
        uri: &lsp_types::Uri,
        file: &SourceFile<'_>,
        tree: &DocumentSymbolTree,
    ) {
        let index = SymbolIndex::new(tree);
        let hits = self.hits;
        for (position, hit) in hits.iter().enumerate().filter(|(_, hit)| hit.uri == uri) {
            let located = index.locate(hit.range, &mut self.steps);
            if let Some(source) = self.source.as_mut() {
                match &located {
                    Some(located) => source.fill(file, position, hit, located),
                    None => source.skip(position, SourceSkipReason::CallBudget),
                }
            }
            let outcome = located.map_or_else(
                || {
                    self.steps_spent = true;
                    EnclosingSymbolOutcome::NotComputed {
                        reason: NotComputedReason::Deadline,
                    }
                },
                |located| located.outcome(),
            );
            if let Some(slot) = self.outcomes.get_mut(position) {
                *slot = Some(outcome);
            }
        }
    }
}

/// What the pass found for one item: its enclosing symbol and, when the source
/// pass ran, its source.
struct ItemResolution {
    enclosing: EnclosingSymbolOutcome,
    source: Option<SourceOutcome>,
}

/// Outcomes for every hit, in input order, plus the call-level summary.
struct Resolution {
    outcomes: Vec<ItemResolution>,
    summary: EnrichmentSummary,
    positions_degraded: Option<PositionDegradation>,
}

const fn skipped_outcome_for(error: &Error) -> EnclosingSymbolOutcome {
    match error {
        Error::CapabilityNotSupported { .. } => EnclosingSymbolOutcome::Unavailable {
            reason: UnavailableReason::CapabilityAbsent,
        },
        Error::DocumentLimitExceeded { .. } => EnclosingSymbolOutcome::NotComputed {
            reason: NotComputedReason::TrackerLimit,
        },
        Error::Timeout(_) => EnclosingSymbolOutcome::Unavailable {
            reason: UnavailableReason::TimedOut,
        },
        _ => EnclosingSymbolOutcome::Unavailable {
            reason: UnavailableReason::RequestFailed,
        },
    }
}

const fn not_computed(reason: NotComputedReason) -> FileResolution {
    FileResolution::Skipped(EnclosingSymbolOutcome::NotComputed { reason })
}

impl Translator {
    /// Attaches enclosing symbols, and for [`LocationContext::SymbolSource`]
    /// source text, to `locations` when `context` asks for it.
    ///
    /// `rule` picks the span a source is cut from.
    pub(super) async fn contextualize_locations(
        &self,
        locations: Vec<NormalizedLocation>,
        context: LocationContext,
        rule: SpanRule,
        positions_degraded: Option<PositionDegradation>,
    ) -> Contextualized<NavigationLocation> {
        let enclosing = match context {
            LocationContext::None => ResultContext::None,
            LocationContext::EnclosingSymbol | LocationContext::SymbolSource => {
                ResultContext::EnclosingSymbol
            }
        };
        let source_rule = (context == LocationContext::SymbolSource).then_some(rule);
        self.contextualize_items(
            locations,
            &(),
            enclosing,
            source_rule,
            |(), item| Hit {
                uri: &item.uri,
                range: &item.range,
                target_range: item.target_range,
            },
            |item, source| NavigationLocation {
                location: Location {
                    uri: LocationUri::Absolute(item.uri),
                    range: item.range,
                    out_of_workspace: item.out_of_workspace,
                },
                source,
            },
        )
        .await
        .with_input_degradation(positions_degraded)
    }

    /// Attaches enclosing symbols to the diagnostics of the file `uri` when
    /// `context` asks for it.
    pub(super) async fn contextualize_diagnostics(
        &self,
        uri: &lsp_types::Uri,
        diagnostics: Vec<Diagnostic>,
        context: ResultContext,
        positions_degraded: Option<PositionDegradation>,
    ) -> Contextualized<Diagnostic> {
        self.contextualize_items(
            diagnostics,
            uri,
            context,
            None,
            |uri, diagnostic| Hit {
                uri,
                range: &diagnostic.range,
                target_range: None,
            },
            |diagnostic, _| diagnostic,
        )
        .await
        .with_input_degradation(positions_degraded)
    }

    /// `shared` is data every hit borrows from besides its own item, such as
    /// the one URI of a file's diagnostics. `finish` builds each output item
    /// from its input and, when `source_rule` is set, its [`SourceOutcome`].
    async fn contextualize_items<I: Send, T, S: Sync + ?Sized>(
        &self,
        items: Vec<I>,
        shared: &S,
        context: ResultContext,
        source_rule: Option<SpanRule>,
        hit: impl for<'a> Fn(&'a S, &'a I) -> Hit<'a> + Sync,
        finish: impl Fn(I, Option<SourceOutcome>) -> T,
    ) -> Contextualized<T> {
        if context == ResultContext::None || items.is_empty() {
            return Contextualized {
                items: items
                    .into_iter()
                    .map(|item| Contextual::from(finish(item, None)))
                    .collect(),
                enrichment: None,
                positions_degraded: None,
            };
        }
        let hits: Vec<Hit<'_>> = items.iter().map(|item| hit(shared, item)).collect();
        let resolution = self.resolve_enclosing(&hits, source_rule).await;
        let items = items
            .into_iter()
            .zip(resolution.outcomes)
            .map(|(item, resolved)| Contextual {
                inner: finish(item, resolved.source),
                enclosing_symbol: Some(resolved.enclosing),
            })
            .collect();
        Contextualized {
            items,
            enrichment: Some(resolution.summary),
            positions_degraded: resolution.positions_degraded,
        }
    }

    async fn resolve_enclosing<'a>(
        &self,
        hits: &'a [Hit<'a>],
        source_rule: Option<SpanRule>,
    ) -> Resolution {
        let mut pass = Pass {
            hits,
            cap: enrichment_file_cap(self.document_tracker.limits().max_documents),
            started: Instant::now(),
            attempted: 0,
            positions_degraded: None,
            steps: StepBudget::new(),
            steps_spent: false,
            source: source_rule.map(|rule| SourcePass::new(rule, hits.len())),
            outcomes: vec![None; hits.len()],
        };
        let mut files: HashMap<&lsp_types::Uri, FileResolution> = HashMap::new();

        for hit in hits {
            if files.contains_key(hit.uri) {
                continue;
            }
            let resolution = Box::pin(self.resolve_file(hit.uri, &mut pass)).await;
            files.insert(hit.uri, resolution);
        }

        let mut name_paths = NamePathBudget::new(MAX_NAME_PATH_BYTES_PER_CALL);
        let outcomes = std::mem::take(&mut pass.outcomes)
            .into_iter()
            .zip(hits)
            .enumerate()
            .map(|(index, (resolved, hit))| {
                let mut enclosing = resolved.unwrap_or_else(|| match files.get(hit.uri) {
                    Some(FileResolution::Skipped(outcome)) => outcome.clone(),
                    Some(FileResolution::Resolved) | None => EnclosingSymbolOutcome::Unavailable {
                        reason: UnavailableReason::RequestFailed,
                    },
                });
                name_paths.apply(&mut enclosing);
                ItemResolution {
                    enclosing,
                    source: pass.source.as_mut().map(|source| source.take(index)),
                }
            })
            .collect();

        let files_enriched = files
            .values()
            .filter(|file| matches!(file, FileResolution::Resolved))
            .count();
        let cut_short = pass.steps_spent
            || name_paths.cut
            || files.values().any(|file| {
                matches!(
                    file,
                    FileResolution::Skipped(EnclosingSymbolOutcome::NotComputed {
                        reason: NotComputedReason::FileCap | NotComputedReason::Deadline
                    })
                )
            });
        Resolution {
            outcomes,
            summary: EnrichmentSummary {
                files_enriched,
                files_skipped: files.len().saturating_sub(files_enriched),
                cut_short,
            },
            positions_degraded: pass.positions_degraded,
        }
    }

    /// Resolves one file's symbol tree. The URI is the server's text, so it
    /// is validated against the workspace roots before the file is opened.
    async fn resolve_file(&self, uri: &lsp_types::Uri, pass: &mut Pass<'_>) -> FileResolution {
        if pass.attempted >= pass.cap {
            return not_computed(NotComputedReason::FileCap);
        }
        let remaining = ENRICHMENT_DEADLINE.saturating_sub(pass.started.elapsed());
        if remaining.is_zero() {
            return not_computed(NotComputedReason::Deadline);
        }
        let Ok(path) = self.parse_file_uri(uri).await else {
            return not_computed(NotComputedReason::OutOfWorkspace);
        };
        pass.attempted = pass.attempted.saturating_add(1);

        let lookup = async {
            let doc = self
                .prepare_gated_document_for_path(
                    &path,
                    IndexingGate::FileLocal(FileLocalCapability::DocumentSymbols),
                )
                .await?;
            let stamp = self.document_tracker.stamp(doc.path(), doc.server_id());
            let FetchedSymbols { doc, ctx, response } = self.fetch_document_symbols(doc).await?;
            let tree = symbol_tree(response, &ctx, doc.uri()).await;
            let file = SourceFile {
                tracker: &self.document_tracker,
                path: doc.path(),
                server: doc.server_id(),
                stamp,
            };
            pass.fill_file(uri, &file, &tree);
            Ok(ctx.positions_degraded())
        };
        match tokio::time::timeout(remaining, lookup).await {
            Err(_elapsed) => FileResolution::Skipped(EnclosingSymbolOutcome::Unavailable {
                reason: UnavailableReason::TimedOut,
            }),
            Ok(Err(error)) => FileResolution::Skipped(skipped_outcome_for(&error)),
            Ok(Ok(degraded)) => {
                pass.positions_degraded = pass.positions_degraded.max(degraded);
                FileResolution::Resolved
            }
        }
    }
}

impl ServerText for EnclosingSymbol {
    fn redact_server_text(&mut self, redactions: &Redactions) {
        let Self {
            name_path,
            kind: _,
            range: _,
            fidelity: _,
        } = self;
        for segment in name_path {
            redactions.note_payload(segment);
        }
    }
}

impl ServerText for EnclosingSymbolOutcome {
    fn redact_server_text(&mut self, redactions: &Redactions) {
        match self {
            Self::Resolved(symbol) => symbol.redact_server_text(redactions),
            Self::TopLevel | Self::NotComputed { reason: _ } | Self::Unavailable { reason: _ } => {}
        }
    }
}

impl<T: ServerText> ServerText for Contextual<T> {
    fn redact_server_text(&mut self, redactions: &Redactions) {
        let Self {
            inner,
            enclosing_symbol,
        } = self;
        inner.redact_server_text(redactions);
        enclosing_symbol.redact_server_text(redactions);
    }
}

#[cfg(test)]
mod contextual_tests {
    use super::*;

    #[test]
    fn test_contextual_serializes_flat_for_any_inner_type() {
        let item = Contextual {
            inner: serde_json::json!({"name": "f"}),
            enclosing_symbol: Some(EnclosingSymbolOutcome::TopLevel),
        };
        let value = serde_json::to_value(&item).unwrap();
        assert_eq!(value["name"], "f");
        assert_eq!(value["enclosing_symbol"]["status"], "top_level");

        let plain = Contextual::from(serde_json::json!({"name": "f"}));
        assert!(
            serde_json::to_value(&plain)
                .unwrap()
                .get("enclosing_symbol")
                .is_none()
        );
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use super::super::dto::Position2D;
    use super::*;

    fn name_path(outcome: &EnclosingSymbolOutcome) -> Vec<&str> {
        match outcome {
            EnclosingSymbolOutcome::Resolved(symbol) => {
                symbol.name_path.iter().map(String::as_str).collect()
            }
            _ => Vec::new(),
        }
    }

    fn nested(depth: u32) -> Symbol {
        let mut current = symbol(&format!("s{depth}"), (1, 1), (9, 1));
        for level in (1..depth).rev() {
            let mut outer = symbol(&format!("s{level}"), (1, 1), (9, 1));
            outer.children = Some(vec![current]);
            current = outer;
        }
        current
    }

    #[test]
    fn test_a_deep_name_path_keeps_the_outermost_and_the_innermost_names() {
        let symbols = [nested(10)];
        let index = SymbolIndex::hierarchical(&symbols);

        let outcome = index
            .locate(&point(2), &mut StepBudget::new())
            .unwrap()
            .outcome();

        assert_eq!(
            name_path(&outcome),
            ["s1", "\u{2026}", "s5", "s6", "s7", "s8", "s9", "s10"]
        );
    }

    #[test]
    fn test_items_past_the_name_path_budget_keep_their_innermost_name() {
        let symbols = [nested(3)];
        let index = SymbolIndex::hierarchical(&symbols);
        let mut budget = NamePathBudget::new(7);
        let mut outcomes: Vec<EnclosingSymbolOutcome> = (0..3)
            .map(|_| {
                index
                    .locate(&point(2), &mut StepBudget::new())
                    .unwrap()
                    .outcome()
            })
            .collect();

        for outcome in &mut outcomes {
            budget.apply(outcome);
        }

        assert_eq!(name_path(&outcomes[0]), ["s1", "s2", "s3"]);
        assert_eq!(name_path(&outcomes[1]), ["s3"]);
        assert_eq!(name_path(&outcomes[2]), ["s3"]);
        assert!(budget.cut);
    }

    fn symbol(name: &str, from: (u32, u32), to: (u32, u32)) -> Symbol {
        let range = Range {
            start: Position2D::at(from.0, from.1),
            end: Position2D::at(to.0, to.1),
        };
        Symbol {
            name: name.to_owned(),
            kind: 12,
            range,
            selection_range: range,
            children: None,
        }
    }

    fn point(line: u32) -> Range {
        Range {
            start: Position2D::at(line, 2),
            end: Position2D::at(line, 3),
        }
    }

    #[test]
    fn test_resolving_many_items_does_not_scan_every_sibling() {
        let symbols: Vec<Symbol> = (1..=40_000)
            .map(|line| symbol("s", (line, 1), (line, 9)))
            .collect();
        let index = SymbolIndex::hierarchical(&symbols);
        let mut budget = StepBudget::new();

        for line in 30_001..=40_000 {
            let located = index.locate(&point(line), &mut budget).unwrap();
            assert_matches!(located.outcome(), EnclosingSymbolOutcome::Resolved(_));
        }

        assert!(MAX_RESOLVE_STEPS - budget.0 <= 20_000, "{}", budget.0);
    }

    #[test]
    fn test_items_past_the_step_budget_are_not_located() {
        let mut symbols = vec![symbol("wide", (1, 1), (2_000, 1))];
        symbols.extend((2..=1_000).map(|line| symbol("s", (line, 1), (line, 2))));
        let index = SymbolIndex::hierarchical(&symbols);
        let mut budget = StepBudget(10);

        assert!(index.locate(&point(1_500), &mut budget).is_none());
    }

    #[test]
    fn test_enrichment_file_cap() {
        assert_eq!(enrichment_file_cap(DocumentLimit::UNLIMITED), 16);
        assert_eq!(enrichment_file_cap(DocumentLimit::new(1)), 1);
        assert_eq!(enrichment_file_cap(DocumentLimit::new(3)), 1);
        assert_eq!(enrichment_file_cap(DocumentLimit::new(8)), 2);
        assert_eq!(enrichment_file_cap(DocumentLimit::new(64)), 16);
        assert_eq!(enrichment_file_cap(DocumentLimit::new(10_000)), 16);
    }
}

#[cfg(test)]
mod server_text_tests {
    use super::super::dto::Position2D;
    use super::*;

    #[test]
    fn test_enclosing_symbol_name_path_passes_through() {
        let secret = "SuperSecretValue123";
        let set = Redactions::new([("API_TOKEN".to_owned(), secret.to_owned())]);
        let mut outcome = EnclosingSymbolOutcome::Resolved(EnclosingSymbol {
            name_path: vec![format!("mod_{secret}"), "f".to_owned()],
            kind: 12,
            range: Range {
                start: Position2D::at(1, 1),
                end: Position2D::at(1, 2),
            },
            fidelity: SymbolFidelity::Hierarchical,
        });
        let before = outcome.clone();

        outcome.redact_server_text(&set);

        assert_eq!(outcome, before);
    }
}
