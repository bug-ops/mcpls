//! Source text of the symbol each location names or sits in.
//!
//! Callers that pass [`LocationContext::SymbolSource`](super::LocationContext) get,
//! per location, a [`SourceOutcome`]: the bounded text of the symbol the item
//! names (a definition) or sits in (a reference), cut out of the document text
//! the tracker already holds. The pass runs inside the enclosing-symbol lookup
//! of [`super::enclosing`], under the same pin, so it adds no LSP request and
//! no disk read.

use std::collections::HashMap;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::Path;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::dto::{Location, Range};
use super::enclosing::{Hit, Located};
use crate::bridge::notifications::DocumentStamp;
use crate::bridge::state::{DocumentTracker, ExcerptError, ExcerptLimits};
use crate::config::ServerId;
use crate::redaction::{Redactions, ServerText};

/// Most lines one item's source may span.
const ITEM_MAX_LINES: NonZeroU32 = NonZeroU32::MIN.saturating_add(199);

/// Most bytes one item's source may hold (16 KiB).
const ITEM_MAX_BYTES: NonZeroUsize = NonZeroUsize::MIN.saturating_add(16 * 1024 - 1);

/// Most bytes of `included` text one call may return (64 KiB).
const CALL_BUDGET_BYTES: usize = 64 * 1024;

/// Most bytes of document text one call may examine while cutting or searching
/// for identifiers (16 MiB), so repeated work on one long line cannot make the
/// call cost `repetitions x line length`.
pub(super) const MAX_SCANNED_BYTES_PER_CALL: usize = 16 * 1024 * 1024;

/// Most distinct spans one call cuts; later new spans are `call_budget`, so a
/// call with many tiny spans cannot make unbounded cuts.
const MAX_SOURCE_CUTS_PER_CALL: usize = 256;

/// Position of an earlier item in the same `locations` list.
///
/// In mcpls output it names an earlier `included` item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
#[schemars(inline)]
pub struct ItemIndex(u32);

impl ItemIndex {
    /// The zero-based index in the `locations` list.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }

    fn of(index: usize) -> Self {
        Self(u32::try_from(index).unwrap_or(u32::MAX))
    }
}

/// Why an item has no source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SourceSkipReason {
    /// No symbol or link range names a span for this item.
    NoSpan,
    /// The span does not fit the remaining per-call budget.
    CallBudget,
    /// The document changed after the symbol lookup, so the ranges no longer fit its text.
    DocumentChanged,
    /// The file's symbol lookup was skipped or failed; the item's `enclosing_symbol` says why.
    SymbolLookupSkipped,
}

/// The source of one location.
///
/// # Examples
///
/// ```
/// use mcpls_core::bridge::SourceOutcome;
///
/// let outcome = SourceOutcome::Included { text: "fn f() {}".to_owned(), truncated: false };
/// let json = serde_json::to_value(&outcome).unwrap();
/// assert_eq!(json["status"], "included");
/// assert_eq!(json["text"], "fn f() {}");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
#[non_exhaustive]
pub enum SourceOutcome {
    /// The symbol's text, at most 200 lines and 16 KiB.
    Included {
        /// The text, lines joined with `\n`.
        text: String,
        /// Whether the text was cut at a size limit.
        truncated: bool,
    },
    /// The same span as an earlier item, whose entry carries the text.
    SameAs {
        /// Index in `locations` of the item that carries the text.
        item: ItemIndex,
    },
    /// No source text for this item, with the reason why.
    NotComputed {
        /// Why the item has no source text.
        reason: SourceSkipReason,
    },
}

impl SourceOutcome {
    const fn skipped(reason: SourceSkipReason) -> Self {
        Self::NotComputed { reason }
    }
}

impl ServerText for SourceOutcome {
    fn redact_server_text(&mut self, redactions: &Redactions) {
        match self {
            Self::Included { text, truncated: _ } => redactions.note_payload(text),
            Self::SameAs { item: _ } | Self::NotComputed { reason: _ } => {}
        }
    }
}

/// A [`Location`] optionally carrying its source text.
///
/// Serializes as the location's own fields with `source` alongside, so the
/// default output of a location tool is unchanged.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "Location")]
pub struct NavigationLocation {
    /// The location itself.
    #[serde(flatten)]
    pub location: Location,
    /// Present only when `context: "symbol_source"` was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "SourceOutcome")]
    pub source: Option<SourceOutcome>,
}

impl From<Location> for NavigationLocation {
    fn from(location: Location) -> Self {
        Self {
            location,
            source: None,
        }
    }
}

impl ServerText for NavigationLocation {
    fn redact_server_text(&mut self, redactions: &Redactions) {
        let Self { location, source } = self;
        location.redact_server_text(redactions);
        source.redact_server_text(redactions);
    }
}

/// Which span of a file an item's source is cut from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SpanRule {
    /// The go-to tools: the symbol the location names, else its link's target range.
    Definition,
    /// `get_references`: the symbol the location sits in.
    EnclosingBody,
}

/// What the pass knows about a span it already met in this call.
#[derive(Debug, Clone, Copy)]
enum SpanSeen {
    Included(ItemIndex),
    OverBudget,
}

/// The tracked file the spans of one lookup are cut from.
pub(super) struct SourceFile<'a> {
    pub(super) tracker: &'a DocumentTracker,
    pub(super) path: &'a Path,
    pub(super) server: &'a ServerId,
    /// The document state before the symbol request; `None` when it was not tracked.
    pub(super) stamp: Option<DocumentStamp>,
}

/// One call's slicing state: the remaining byte budget, the spans already
/// sliced and the outcome of every item.
pub(super) struct SourcePass<'a> {
    rule: SpanRule,
    remaining: usize,
    scan_remaining: usize,
    cuts: usize,
    seen: HashMap<(&'a lsp_types::Uri, Range), SpanSeen>,
    outcomes: Vec<SourceOutcome>,
}

impl<'a> SourcePass<'a> {
    /// A pass over `items` items, all skipped until their file is filled.
    pub(super) fn new(rule: SpanRule, items: usize) -> Self {
        Self {
            rule,
            remaining: CALL_BUDGET_BYTES,
            scan_remaining: MAX_SCANNED_BYTES_PER_CALL,
            cuts: 0,
            seen: HashMap::with_capacity(items.min(MAX_SOURCE_CUTS_PER_CALL)),
            outcomes: vec![SourceOutcome::skipped(SourceSkipReason::SymbolLookupSkipped); items],
        }
    }

    /// The outcome of item `index`; an item no file filled is skipped.
    pub(super) fn take(&mut self, index: usize) -> SourceOutcome {
        let unfilled = SourceOutcome::skipped(SourceSkipReason::SymbolLookupSkipped);
        match self.outcomes.get_mut(index) {
            Some(slot) => std::mem::replace(slot, unfilled),
            None => unfilled,
        }
    }

    /// Cuts the source of item `index`, a `hit` in `file` located at
    /// `located`; items are filled in order.
    pub(super) fn fill(
        &mut self,
        file: &SourceFile<'_>,
        index: usize,
        hit: &'a Hit<'a>,
        located: &Located<'_, '_>,
    ) {
        let outcome = self.outcome_for_hit(file, index, hit, located);
        self.set(index, outcome);
    }

    /// Records why item `index` has no source.
    pub(super) fn skip(&mut self, index: usize, reason: SourceSkipReason) {
        self.set(index, SourceOutcome::skipped(reason));
    }

    fn set(&mut self, index: usize, outcome: SourceOutcome) {
        if let Some(slot) = self.outcomes.get_mut(index) {
            *slot = outcome;
        }
    }

    fn outcome_for_hit(
        &mut self,
        file: &SourceFile<'_>,
        index: usize,
        hit: &'a Hit<'a>,
        located: &Located<'_, '_>,
    ) -> SourceOutcome {
        let Some(span) = self.span_of(hit, located) else {
            return SourceOutcome::skipped(SourceSkipReason::NoSpan);
        };
        match self.seen.get(&(hit.uri, span)) {
            Some(SpanSeen::Included(item)) => return SourceOutcome::SameAs { item: *item },
            Some(SpanSeen::OverBudget) => {
                return SourceOutcome::skipped(SourceSkipReason::CallBudget);
            }
            None => {}
        }
        let Some(stamp) = file.stamp else {
            return SourceOutcome::skipped(SourceSkipReason::DocumentChanged);
        };
        if self.remaining == 0 || self.scan_remaining == 0 || self.cuts >= MAX_SOURCE_CUTS_PER_CALL
        {
            return SourceOutcome::skipped(SourceSkipReason::CallBudget);
        }
        self.cuts = self.cuts.saturating_add(1);
        let limits = ExcerptLimits {
            max_lines: ITEM_MAX_LINES,
            max_bytes: ITEM_MAX_BYTES,
        };
        let excerpt = file
            .tracker
            .excerpt(file.path, file.server, stamp, &span, limits);
        if let Ok(excerpt) = &excerpt {
            self.scan_remaining = self.scan_remaining.saturating_sub(excerpt.scanned);
        }
        match excerpt {
            Err(ExcerptError::Changed | ExcerptError::Untracked) => {
                SourceOutcome::skipped(SourceSkipReason::DocumentChanged)
            }
            Ok(excerpt) if excerpt.text.len() > self.remaining => {
                self.seen.insert((hit.uri, span), SpanSeen::OverBudget);
                SourceOutcome::skipped(SourceSkipReason::CallBudget)
            }
            Ok(excerpt) => {
                self.remaining = self.remaining.saturating_sub(excerpt.text.len());
                self.seen
                    .insert((hit.uri, span), SpanSeen::Included(ItemIndex::of(index)));
                SourceOutcome::Included {
                    text: excerpt.text,
                    truncated: excerpt.truncated,
                }
            }
        }
    }

    fn span_of(&self, hit: &Hit<'_>, located: &Located<'_, '_>) -> Option<Range> {
        match self.rule {
            SpanRule::EnclosingBody => located.enclosing_range(),
            SpanRule::Definition => located.definition_span(hit.range).or(hit.target_range),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use std::path::PathBuf;

    use super::super::dto::Symbol;
    use super::super::enclosing::{EnclosingSymbolOutcome, StepBudget, SymbolIndex};
    use super::super::symbols::DocumentSymbolTree;
    use super::*;
    use crate::bridge::{Position2D, ResourceLimits};

    fn span(line: u32, from: u32, to: u32) -> Range {
        Range {
            start: Position2D::at(line, from),
            end: Position2D::at(line, to),
        }
    }

    fn line_symbol(line: u32, width: u32) -> Symbol {
        Symbol {
            name: format!("s{line}"),
            kind: 12,
            range: span(line, 1, width + 1),
            selection_range: span(line, 1, 2),
            children: None,
        }
    }

    fn open(tracker: &DocumentTracker, path: &str, text: &str) -> (PathBuf, ServerId) {
        let path = PathBuf::from(path);
        let server = ServerId::from_static("rust");
        tracker.open(path.clone(), text.to_owned()).unwrap();
        tracker.set_synced_version_for_test(&path, &server, 1);
        (path, server)
    }

    fn fill_file<'a>(
        pass: &mut SourcePass<'a>,
        file: &SourceFile<'_>,
        tree: &DocumentSymbolTree,
        hits: impl Iterator<Item = (usize, &'a Hit<'a>)>,
    ) {
        let index = SymbolIndex::new(tree);
        let mut steps = StepBudget::new();
        for (position, hit) in hits {
            let located = index.locate(hit.range, &mut steps).unwrap();
            pass.fill(file, position, hit, &located);
        }
    }

    fn tracker() -> DocumentTracker {
        DocumentTracker::new(ResourceLimits::default(), HashMap::new())
    }

    fn hits<'a>(uri: &'a lsp_types::Uri, ranges: &'a [Range]) -> Vec<Hit<'a>> {
        ranges
            .iter()
            .map(|range| Hit {
                uri,
                range,
                target_range: None,
            })
            .collect()
    }

    #[test]
    fn test_no_excerpt_is_cut_once_the_call_budget_is_spent() {
        let tracker = tracker();
        let wide = "a".repeat(20_000);
        let (a, server) = open(&tracker, "/test/a.rs", &format!("{wide}\n").repeat(4));
        let (b, _) = open(&tracker, "/test/b.rs", "x\n");
        let stale = tracker.stamp(&b, &server);
        tracker.set_synced_version_for_test(&b, &server, 99);
        let a_tree =
            DocumentSymbolTree::Hierarchical((1..=4).map(|l| line_symbol(l, 20_000)).collect());
        let b_tree = DocumentSymbolTree::Hierarchical(vec![line_symbol(1, 1)]);
        let a_ranges: Vec<Range> = (1..=4).map(|l| span(l, 2, 4)).collect();
        let a_hits_uri = lsp_types::Uri::from("file:///test/a.rs");
        let a_hits = hits(&a_hits_uri, &a_ranges);
        let b_ranges = [span(1, 1, 2)];
        let b_hits_uri = lsp_types::Uri::from("file:///test/b.rs");
        let b_hits = hits(&b_hits_uri, &b_ranges);
        let mut pass = SourcePass::new(SpanRule::EnclosingBody, 5);

        fill_file(
            &mut pass,
            &SourceFile {
                tracker: &tracker,
                path: &a,
                server: &server,
                stamp: tracker.stamp(&a, &server),
            },
            &a_tree,
            a_hits.iter().enumerate(),
        );
        fill_file(
            &mut pass,
            &SourceFile {
                tracker: &tracker,
                path: &b,
                server: &server,
                stamp: stale,
            },
            &b_tree,
            b_hits.iter().map(|hit| (4, hit)),
        );

        let outcomes: Vec<SourceOutcome> = (0..5).map(|index| pass.take(index)).collect();
        assert!(
            outcomes[..4]
                .iter()
                .all(|outcome| matches!(outcome, SourceOutcome::Included { .. }))
        );
        assert_eq!(
            outcomes[4],
            SourceOutcome::skipped(SourceSkipReason::CallBudget),
            "a stale stamp would read document_changed if an excerpt were cut"
        );
    }

    #[test]
    fn test_an_item_no_file_filled_is_symbol_lookup_skipped() {
        let mut pass = SourcePass::new(SpanRule::EnclosingBody, 2);
        let skipped = SourceOutcome::skipped(SourceSkipReason::SymbolLookupSkipped);
        assert_eq!(pass.take(1), skipped);
        assert_eq!(pass.take(99), skipped);
    }

    fn lines_symbol(name: &str, from: u32, to: u32, selection_line: u32) -> Symbol {
        Symbol {
            name: name.to_owned(),
            kind: 12,
            range: Range {
                start: Position2D::at(from, 1),
                end: Position2D::at(to, 1),
            },
            selection_range: span(selection_line, 1, 2),
            children: None,
        }
    }

    /// #931: overlapping siblings resolve to the innermost one, in any server
    /// order, and agree with the enclosing-symbol rule.
    #[test]
    fn test_definition_span_picks_the_innermost_overlapping_sibling() {
        let outer = lines_symbol("A", 1, 10, 1);
        let inner = lines_symbol("B", 5, 6, 5);
        let item = span(5, 1, 2);
        let inner_range = inner.range;
        for symbols in [vec![outer.clone(), inner.clone()], vec![inner, outer]] {
            let tree = DocumentSymbolTree::Hierarchical(symbols);
            let index = SymbolIndex::new(&tree);
            let located = index.locate(&item, &mut StepBudget::new()).unwrap();
            assert_eq!(located.definition_span(&item), Some(inner_range));
            assert_eq!(
                located.outcome(),
                EnclosingSymbolOutcome::Resolved(crate::bridge::EnclosingSymbol {
                    name_path: vec!["B".to_owned()],
                    kind: 12,
                    range: inner_range,
                    fidelity: crate::bridge::SymbolFidelity::Hierarchical,
                })
            );
        }
    }

    /// #927: 256 spans at deep columns of one multi-megabyte line cost the
    /// per-call scan budget plus one cut, not `256 x line length`.
    #[test]
    fn test_spans_deep_in_one_huge_line_stop_at_the_scan_budget() {
        const LINE_UNITS: u32 = 2_000_000;
        let tracker = tracker();
        let line_bytes = "\u{e9}".len() * LINE_UNITS as usize;
        let (path, server) = open(
            &tracker,
            "/test/wide.rs",
            &"\u{e9}".repeat(LINE_UNITS as usize),
        );
        let columns: Vec<u32> = (0..300).map(|i| LINE_UNITS / 2 + i * 1_000).collect();
        let tree = DocumentSymbolTree::Hierarchical(
            columns
                .iter()
                .map(|&from| Symbol {
                    name: format!("s{from}"),
                    kind: 12,
                    range: span(1, from, from + 10),
                    selection_range: span(1, from, from + 1),
                    children: None,
                })
                .collect(),
        );
        let ranges: Vec<Range> = columns
            .iter()
            .map(|&from| span(1, from + 1, from + 2))
            .collect();
        let all_hits_uri = lsp_types::Uri::from("file:///test/wide.rs");
        let all_hits = hits(&all_hits_uri, &ranges);
        let mut pass = SourcePass::new(SpanRule::EnclosingBody, all_hits.len());

        fill_file(
            &mut pass,
            &SourceFile {
                tracker: &tracker,
                path: &path,
                server: &server,
                stamp: tracker.stamp(&path, &server),
            },
            &tree,
            all_hits.iter().enumerate(),
        );

        let outcomes: Vec<SourceOutcome> = (0..all_hits.len()).map(|i| pass.take(i)).collect();
        let included = outcomes
            .iter()
            .filter(|outcome| matches!(outcome, SourceOutcome::Included { .. }))
            .count();
        let budgeted = outcomes
            .iter()
            .filter(|outcome| **outcome == SourceOutcome::skipped(SourceSkipReason::CallBudget))
            .count();
        let most_cuts = MAX_SCANNED_BYTES_PER_CALL / (line_bytes / 2) + 1;
        assert!(
            included <= most_cuts,
            "{included} cuts for {line_bytes} bytes"
        );
        assert!(included >= 1, "the budget must not cut every item");
        assert!(budgeted > 0, "the budget must stop later items");
        assert_eq!(included + budgeted, all_hits.len());
        assert!(pass.cuts <= most_cuts, "{}", pass.cuts);
    }

    /// A span whose first line is past the end of the text still costs the
    /// walk to the end, so it spends the scan budget too.
    #[test]
    fn test_spans_on_a_line_past_eof_spend_the_scan_budget() {
        let tracker = tracker();
        let (path, server) = open(&tracker, "/test/eof.rs", &"a".repeat(2_000_000));
        let columns: Vec<u32> = (1..=300).collect();
        let tree = DocumentSymbolTree::Hierarchical(
            columns
                .iter()
                .map(|&from| Symbol {
                    name: format!("s{from}"),
                    kind: 12,
                    range: span(5, from, from + 10),
                    selection_range: span(5, from, from + 1),
                    children: None,
                })
                .collect(),
        );
        let ranges: Vec<Range> = columns
            .iter()
            .map(|&from| span(5, from + 1, from + 2))
            .collect();
        let all_hits_uri = lsp_types::Uri::from("file:///test/eof.rs");
        let all_hits = hits(&all_hits_uri, &ranges);
        let mut pass = SourcePass::new(SpanRule::EnclosingBody, all_hits.len());

        fill_file(
            &mut pass,
            &SourceFile {
                tracker: &tracker,
                path: &path,
                server: &server,
                stamp: tracker.stamp(&path, &server),
            },
            &tree,
            all_hits.iter().enumerate(),
        );

        assert!(
            pass.cuts <= MAX_SCANNED_BYTES_PER_CALL / 2_000_000 + 1,
            "{}",
            pass.cuts
        );
        assert_eq!(
            pass.take(all_hits.len() - 1),
            SourceOutcome::skipped(SourceSkipReason::CallBudget)
        );
    }

    #[test]
    fn test_the_257th_distinct_span_is_call_budget() {
        let tracker = tracker();
        let (path, server) = open(&tracker, "/test/many.rs", &"x\n".repeat(300));
        let tree = DocumentSymbolTree::Hierarchical((1..=300).map(|l| line_symbol(l, 1)).collect());
        let ranges: Vec<Range> = (1..=300).map(|l| span(l, 1, 2)).collect();
        let all_hits_uri = lsp_types::Uri::from("file:///test/many.rs");
        let all_hits = hits(&all_hits_uri, &ranges);
        let mut pass = SourcePass::new(SpanRule::EnclosingBody, all_hits.len());

        fill_file(
            &mut pass,
            &SourceFile {
                tracker: &tracker,
                path: &path,
                server: &server,
                stamp: tracker.stamp(&path, &server),
            },
            &tree,
            all_hits.iter().enumerate(),
        );

        let outcomes: Vec<SourceOutcome> =
            (0..all_hits.len()).map(|index| pass.take(index)).collect();
        assert_matches!(outcomes[255], SourceOutcome::Included { .. });
        assert_eq!(
            outcomes[256],
            SourceOutcome::skipped(SourceSkipReason::CallBudget)
        );
        assert_eq!(
            outcomes[299],
            SourceOutcome::skipped(SourceSkipReason::CallBudget)
        );
    }
}
