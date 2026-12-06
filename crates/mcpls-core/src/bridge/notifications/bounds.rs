//! Size bounds the cache applies to every diagnostics list it stores, pushed or
//! pulled.

use lsp_types::{Diagnostic as LspDiagnostic, Uri};
use tracing::warn;

use super::{ReportedSeverity, message_as_str};
use crate::util::{json_len, truncate_str, truncate_string};

/// Maximum size, in bytes, of a single cached log message, server message,
/// or a single diagnostic's free-form `message` text.
///
/// `MAX_LOG_ENTRIES`/`MAX_SERVER_MESSAGES`/`MAX_DIAGNOSTIC_ENTRIES` bound
/// the *number* of cached entries, but not the size of any one entry -- a
/// spawned LSP server could publish a single pathologically large message
/// and still fit under those caps while consuming unbounded memory (#311).
/// This is independent of the transport-level `MAX_CONTENT_LENGTH` cap in
/// `lsp::transport`, which bounds a whole JSON-RPC frame, not one field
/// within it. 256 KiB comfortably fits any realistic diagnostic or log
/// message while still capping the worst case.
///
/// This alone does not bound a whole diagnostics *entry* (a
/// `Vec<LspDiagnostic>`), only one diagnostic's `message` field -- see
/// `MAX_DIAGNOSTICS_ENTRY_BYTES` for the entry-level cap.
pub(super) const MAX_ENTRY_TEXT_BYTES: usize = 256 * 1024;

/// Maximum serialized size, in bytes, of a single document's *whole*
/// diagnostics list (`Vec<LspDiagnostic>`), enforced by
/// [`cap_diagnostics_entry_size`].
///
/// `MAX_ENTRY_TEXT_BYTES` alone does not bound this: it only truncates one
/// diagnostic's `message` field, but the list's *length* is uncapped, and
/// `LspDiagnostic` carries several more free-form or arbitrary-JSON fields
/// besides `message` (`source`, `code`, `code_description`,
/// `related_information`, `data`). A hostile server can stay under
/// `MAX_ENTRY_TEXT_BYTES` on every individual message while still
/// publishing e.g. 100k diagnostics for one URI, or a single diagnostic
/// with a multi-MiB `data` blob -- both still fit under the transport-level
/// `lsp::transport::MAX_CONTENT_LENGTH` (10 MiB) per notification, and
/// `MAX_DIAGNOSTIC_ENTRIES` bounds only the *number* of distinct cached
/// URIs, not their individual size, so up to 1000 such entries could
/// otherwise accumulate to gigabytes. 1 MiB is far larger than any
/// realistic diagnostics list for one file, and combined with
/// `MAX_DIAGNOSTIC_ENTRIES` bounds the cache's total diagnostics footprint
/// to roughly 1 GiB in the worst case.
pub(super) const MAX_DIAGNOSTICS_ENTRY_BYTES: usize = 1024 * 1024;

/// Diagnostics bounded the way the cache stores them: messages truncated and
/// the list capped, so a pull report cannot skip the limits a push obeys.
///
/// The byte size is recorded when the list is bounded, so sizing a buffer for
/// it needs no second serialization.
#[derive(Debug)]
pub struct BoundedDiagnostics {
    list: Vec<LspDiagnostic>,
    bytes: usize,
}

impl BoundedDiagnostics {
    /// The bounded list.
    pub(crate) fn into_vec(self) -> Vec<LspDiagnostic> {
        self.list
    }

    /// The bounded list, borrowed.
    pub(crate) fn as_slice(&self) -> &[LspDiagnostic] {
        &self.list
    }

    /// The bytes the list takes in a buffer: an upper bound of its serialized
    /// size, recorded when it was bounded.
    pub(crate) const fn buffered_bytes(&self) -> usize {
        self.bytes
    }

    /// A list kept as given, for a test that stores what the cache never would.
    #[cfg(test)]
    pub(super) fn unbounded(list: Vec<LspDiagnostic>) -> Self {
        let bytes = serialized_len(&list).unwrap_or(MAX_DIAGNOSTICS_ENTRY_BYTES);
        Self { list, bytes }
    }

    /// Truncates each message to `MAX_ENTRY_TEXT_BYTES` and bounds the list to
    /// `MAX_DIAGNOSTICS_ENTRY_BYTES`, keeping the most severe diagnostics when
    /// the list has to be cut.
    pub(crate) fn new(uri: &Uri, mut diagnostics: Vec<LspDiagnostic>) -> Self {
        for diagnostic in &mut diagnostics {
            let placeholder = lsp_types::Message::String(String::new());
            diagnostic.message = truncate_message(
                std::mem::replace(&mut diagnostic.message, placeholder),
                MAX_ENTRY_TEXT_BYTES,
            );
        }
        let bytes = cap_diagnostics_entry_size(uri, &mut diagnostics);
        Self {
            list: diagnostics,
            bytes,
        }
    }
}

/// Conservative fixed-field/JSON-structure overhead assumed per diagnostic
/// (`range`, `severity`, and object/field-name punctuation) by
/// [`cap_diagnostics_entry_size`]'s cheap size estimate. Deliberately
/// generous relative to the true overhead (`range` alone serializes to
/// roughly 70 bytes) so the estimate can only ever *overcount*, never
/// undercount, actual serialized size.
const DIAGNOSTIC_ESTIMATE_OVERHEAD_BYTES: usize = 256;

/// Worst-case JSON string-escaping expansion factor, applied to each raw
/// string field's byte length in [`cap_diagnostics_entry_size`]'s cheap
/// size estimate.
///
/// A raw byte's serialized JSON form is at most 6 bytes: `"` and `\` and
/// the five control characters with a short escape (`\b \f \n \r \t`) cost
/// 2 bytes, but every other control character (`U+0000`..=`U+001F`, e.g.
/// NUL) has no short escape and is emitted as `\u00XX` -- 6 bytes for 1 raw
/// byte. The original estimate summed raw string lengths directly and
/// could *undercount* an escape-heavy string (e.g. all-NUL) by up to this
/// factor, letting an oversized entry skip the real `fits` check
/// entirely -- multiplying by it keeps the estimate a true upper bound on
/// serialized size rather than merely a typical-case guess.
const JSON_ESCAPE_WORST_CASE_FACTOR: usize = 6;

/// Last-resort message length used by [`cap_diagnostics_entry_size`]'s
/// terminal-enforcement fallback -- small enough that a single diagnostic
/// (fixed-size `range`/`severity` plus this one short string, every other
/// field cleared) can never approach [`MAX_DIAGNOSTICS_ENTRY_BYTES`]
/// regardless of JSON encoding overhead.
pub(super) const DIAGNOSTIC_TERMINAL_FALLBACK_MESSAGE_BYTES: usize = 1024;

/// Largest `k` such that `fits(&diagnostics[..k])`, found via binary search
/// rather than a linear scan or a flat halve (#311 S6).
///
/// Correct because a JSON array's serialized length is monotonically
/// non-decreasing in its element count -- appending a diagnostic can only
/// add bytes, never remove them -- so `fits(&diagnostics[..k])` is `true`
/// for a contiguous run of small `k` and `false` for every larger `k`,
/// exactly the shape a boundary binary search requires. `fits(&[])` is
/// always `true`, so the search is well-defined even if no diagnostic at
/// all fits individually.
fn largest_fitting_prefix(
    diagnostics: &[LspDiagnostic],
    fits: impl Fn(&[LspDiagnostic]) -> bool,
) -> usize {
    let (mut lo, mut hi) = (0usize, diagnostics.len());
    #[expect(
        clippy::arithmetic_side_effects,
        clippy::indexing_slicing,
        reason = "binary search over 0..=len: lo < hi gives mid in 1..=hi"
    )]
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if fits(&diagnostics[..mid]) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

/// Truncates a diagnostic's free-form `message` to at most `max_bytes`,
/// regardless of whether it is a plain string or `MarkupContent`.
pub(super) fn truncate_message(
    message: lsp_types::Message,
    max_bytes: usize,
) -> lsp_types::Message {
    match message {
        lsp_types::Message::String(s) => lsp_types::Message::String(truncate_string(s, max_bytes)),
        lsp_types::Message::MarkupContent(mut m) => {
            m.value = truncate_string(m.value, max_bytes);
            lsp_types::Message::MarkupContent(m)
        }
    }
}

/// Overhead assumed for each present `codeDescription`, `tags` array or
/// `relatedInformation` entry, on top of its strings: key names, punctuation
/// and, for a related entry, its fixed-size `range` (about 100 bytes).
const NESTED_FIELD_ESTIMATE_OVERHEAD_BYTES: usize = 256;

/// Serialized size bound of one `tags` element: a `u32` is at most 10 digits,
/// plus the separating comma.
const DIAGNOSTIC_TAG_ESTIMATE_BYTES: usize = 11;

fn uri_len(uri: &Uri) -> usize {
    let text: &str = uri.as_ref();
    text.len()
}

/// The bytes of `d`'s string-valued fields that JSON escaping can expand,
/// `data` excluded.
fn raw_string_bytes(d: &LspDiagnostic) -> usize {
    let related = d
        .related_information
        .iter()
        .flatten()
        .fold(0usize, |sum, r| {
            sum.saturating_add(uri_len(&r.location.uri))
                .saturating_add(r.message.len())
        });
    message_as_str(&d.message)
        .len()
        .saturating_add(d.source.as_deref().map_or_default(str::len))
        .saturating_add(match &d.code {
            Some(lsp_types::Code::String(s)) => s.len(),
            _ => 0,
        })
        .saturating_add(d.code_description.as_ref().map_or(0, |c| uri_len(&c.href)))
        .saturating_add(related)
}

/// An upper bound of one diagnostic's serialized size, valid when it has no
/// `data`.
fn diagnostic_size_estimate(d: &LspDiagnostic) -> usize {
    let nested_fields = usize::from(d.code_description.is_some())
        .saturating_add(usize::from(d.tags.is_some()))
        .saturating_add(d.related_information.as_ref().map_or(0, Vec::len));
    let tag_bytes = d
        .tags
        .as_ref()
        .map_or(0, |t| t.len().saturating_mul(DIAGNOSTIC_TAG_ESTIMATE_BYTES));
    raw_string_bytes(d)
        .saturating_mul(JSON_ESCAPE_WORST_CASE_FACTOR)
        .saturating_add(DIAGNOSTIC_ESTIMATE_OVERHEAD_BYTES)
        .saturating_add(nested_fields.saturating_mul(NESTED_FIELD_ESTIMATE_OVERHEAD_BYTES))
        .saturating_add(tag_bytes)
}

/// An upper bound of the serialized size of `diagnostics`, or `None` when a
/// diagnostic carries `data`, whose arbitrary JSON needs real serialization to
/// size.
fn cheap_size_estimate(diagnostics: &[LspDiagnostic]) -> Option<usize> {
    diagnostics
        .iter()
        .all(|d| d.data.is_none())
        .then(|| diagnostics.iter().map(diagnostic_size_estimate).sum())
}

/// The serialized length of `diagnostics`, or `None` if serialization fails.
fn serialized_len(diagnostics: &[LspDiagnostic]) -> Option<usize> {
    json_len(&diagnostics)
}

/// Bounds `diagnostics`' serialized size to at most
/// `MAX_DIAGNOSTICS_ENTRY_BYTES` (#311 C1 fix).
///
/// Measures the list's *actual* serialized size via `serde_json::to_vec`
/// rather than bounding each field individually -- that covers every
/// field on `LspDiagnostic` (`source`, `code`, `code_description`,
/// `related_information`, `data`, `tags`) at once, not just `message`.
///
/// # Guarantee
///
/// The postcondition -- the returned list's serialized size is at most
/// `MAX_DIAGNOSTICS_ENTRY_BYTES` -- is enforced directly by a final,
/// unconditional check at the end of this function, not merely assumed to
/// follow from the field-specific mitigations below it. Those mitigations
/// are best-effort (preserve as much real content as fits) and only cover
/// the fields known today; the terminal step is what actually guarantees
/// the bound holds even if a mitigation is incomplete or `LspDiagnostic`
/// gains a new unbounded field in a future `lsp-types` upgrade.
///
/// # Cost (#311 S5)
///
/// `publishDiagnostics` is a hot path (rust-analyzer republishes
/// whole-workspace diagnostics on every save), so this avoids a full
/// `serde_json` serialization pass whenever every diagnostic's size is
/// cheaply accountable from `message`/`source`/`code` alone (i.e. none
/// carry `data`, `code_description`, `related_information`, or `tags`,
/// each of which needs real serialization to size safely) and a
/// conservative *upper bound* on their sum already fits. The estimate is
/// not their raw byte length: JSON string escaping can expand a byte up to
/// [`JSON_ESCAPE_WORST_CASE_FACTOR`]-fold (a NUL-heavy string previously
/// let this fast path undercount actual serialized size by that much and
/// skip the real `fits` check below entirely), so raw lengths are
/// multiplied by that factor before comparing against the cap.
///
/// # Visibility (#311 S7)
///
/// Every mitigation that drops or truncates real content -- discarding
/// diagnostics entirely, or clearing a survivor's `data` (which the LSP
/// spec says is preserved through to a later `textDocument/codeAction`
/// request, so losing it can silently break that diagnostic's quick fix)
/// -- logs a `tracing::warn!` so the degradation is visible rather than a
/// silent, hard-to-diagnose gap in what a caller sees.
///
/// # Returns
///
/// The size of the list as it stands on return: the cheap estimate (an upper
/// bound) when that already fits, otherwise the measured serialized length of
/// the final list. A measurement taken while searching for a fitting prefix
/// is never returned, since the list shrinks afterwards.
pub(super) fn cap_diagnostics_entry_size(uri: &Uri, diagnostics: &mut Vec<LspDiagnostic>) -> usize {
    let measured_fit = |ds: &[LspDiagnostic]| {
        // A serialization error is conservatively treated as "does not
        // fit" (triggers the mitigations below) rather than as success.
        // `LspDiagnostic`'s fields can't actually produce one in practice
        // (no floats, no non-string map keys anywhere in `Diagnostic` or
        // `serde_json::Value`'s own object representation), but failing
        // safe costs nothing here.
        serialized_len(ds).filter(|&len| len <= MAX_DIAGNOSTICS_ENTRY_BYTES)
    };
    let fits = |ds: &[LspDiagnostic]| measured_fit(ds).is_some();

    if let Some(estimated) = cheap_size_estimate(diagnostics)
        .filter(|&estimated| estimated <= MAX_DIAGNOSTICS_ENTRY_BYTES)
    {
        return estimated;
    }

    if let Some(measured) = measured_fit(diagnostics) {
        return measured;
    }

    let original_count = diagnostics.len();

    // Prefer dropping lower-severity diagnostics first (a stable sort, so
    // same-severity diagnostics keep their original -- typically
    // file-position -- relative order), then keep the largest prefix that
    // actually fits rather than a flat halve, which both overshoots (a
    // list one byte over the cap would otherwise lose half its
    // diagnostics) and was severity-blind (would keep hundreds of leading
    // HINT-level noise over a later ERROR). At least one diagnostic is
    // always kept here so the mitigations below have a survivor to act on.
    diagnostics.sort_by_key(ReportedSeverity::of);
    let keep = largest_fitting_prefix(diagnostics, fits).max(1);
    diagnostics.truncate(keep);
    if diagnostics.len() < original_count {
        warn!(
            uri = %uri.as_ref(),
            cap_bytes = MAX_DIAGNOSTICS_ENTRY_BYTES,
            kept = diagnostics.len(),
            original_count,
            "diagnostics exceeded the cache cap; kept the highest-severity ones"
        );
    }

    // Drop opaque/structured fields first -- cheap, and often enough on
    // its own (e.g. the single-huge-`data`-blob shape).
    if diagnostics.len() == 1 && !fits(diagnostics) {
        #[expect(clippy::indexing_slicing, reason = "len == 1 checked above")]
        let diagnostic = &mut diagnostics[0];
        let had_data = diagnostic.data.is_some();
        diagnostic.data = None;
        diagnostic.code_description = None;
        diagnostic.related_information = None;
        diagnostic.tags = None;
        warn!(
            uri = %uri.as_ref(),
            quick_fix_may_not_resolve = had_data,
            "diagnostic exceeded the cache cap; dropped its data/code_description/\
             related_information/tags fields"
        );
    }

    // Still oversized: `source`/`code` (plain strings, unlike the opaque
    // fields above) are truncated rather than dropped, to preserve some
    // content.
    if diagnostics.len() == 1 && !fits(diagnostics) {
        #[expect(clippy::indexing_slicing, reason = "len == 1 checked above")]
        let diagnostic = &mut diagnostics[0];
        if let Some(source) = &diagnostic.source {
            diagnostic.source = Some(truncate_str(source, MAX_ENTRY_TEXT_BYTES));
        }
        if let Some(lsp_types::Code::String(code)) = &diagnostic.code {
            diagnostic.code = Some(lsp_types::Code::String(truncate_str(
                code,
                MAX_ENTRY_TEXT_BYTES,
            )));
        }
    }

    // Terminal enforcement: guarantee the postcondition directly rather
    // than trusting the mitigations above to have covered every case --
    // see this function's doc.
    if let Some(measured) = measured_fit(diagnostics) {
        return measured;
    }
    diagnostics.truncate(1);
    if let Some(diagnostic) = diagnostics.first_mut() {
        let placeholder = lsp_types::Message::String(String::new());
        diagnostic.message = truncate_message(
            std::mem::replace(&mut diagnostic.message, placeholder),
            DIAGNOSTIC_TERMINAL_FALLBACK_MESSAGE_BYTES,
        );
        diagnostic.source = None;
        diagnostic.code = None;
        diagnostic.code_description = None;
        diagnostic.related_information = None;
        diagnostic.tags = None;
        diagnostic.data = None;
    }
    warn!(
        uri = %uri.as_ref(),
        message_bytes = DIAGNOSTIC_TERMINAL_FALLBACK_MESSAGE_BYTES,
        "diagnostic still exceeded the cache cap after every other mitigation; \
         truncated its message and cleared all other fields"
    );
    serialized_len(diagnostics).unwrap_or(MAX_DIAGNOSTICS_ENTRY_BYTES)
}

#[cfg(test)]
mod tests {
    use lsp_types::{
        CodeDescription, DiagnosticRelatedInformation, DiagnosticTag, Location, Position, Range,
    };
    use proptest::prelude::*;

    use super::*;

    fn diagnostic(message: String) -> LspDiagnostic {
        LspDiagnostic {
            range: Range {
                start: Position {
                    line: u32::MAX,
                    character: u32::MAX,
                },
                end: Position {
                    line: u32::MAX,
                    character: u32::MAX,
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

    fn uri(text: String) -> Uri {
        Uri::from(text)
    }

    fn rich_diagnostic(text: &str, tags: Vec<DiagnosticTag>, related: usize) -> LspDiagnostic {
        let mut d = diagnostic(text.to_owned());
        d.source = Some(text.to_owned());
        d.code = Some(lsp_types::Code::String(text.to_owned()));
        d.code_description = Some(CodeDescription::new(uri(format!("https://x/{text}"))));
        d.tags = Some(tags);
        d.related_information = Some(
            (0..related)
                .map(|_| {
                    DiagnosticRelatedInformation::new(
                        Location::new(uri(format!("file:///{text}")), d.range),
                        text.to_owned(),
                    )
                })
                .collect(),
        );
        d
    }

    #[test]
    fn tags_code_description_and_related_information_keep_the_cheap_estimate() {
        let list = vec![rich_diagnostic(
            "boom",
            vec![DiagnosticTag::Unnecessary, DiagnosticTag::Deprecated],
            2,
        )];
        let estimate = cheap_size_estimate(&list).expect("no data, so estimable");
        assert!(estimate >= serialized_len(&list).expect("serializes"));
        assert!(estimate <= MAX_DIAGNOSTICS_ENTRY_BYTES);
    }

    #[test]
    fn data_still_needs_a_measurement() {
        let mut d = diagnostic("boom".to_owned());
        d.data = Some(serde_json::json!({"k": 1}));
        assert!(cheap_size_estimate(&[d]).is_none());
    }

    #[test]
    fn a_publish_with_tags_is_sized_by_the_estimate() {
        let mut list = vec![rich_diagnostic("x", vec![DiagnosticTag::Deprecated], 1)];
        let expected = cheap_size_estimate(&list).expect("estimable");
        let bytes = cap_diagnostics_entry_size(&uri("file:///a.rs".to_owned()), &mut list);
        assert_eq!(bytes, expected);
        assert_eq!(list.len(), 1);
    }

    fn escape_heavy() -> impl Strategy<Value = String> {
        proptest::collection::vec(
            prop_oneof![
                Just('\u{0}'),
                Just('"'),
                Just('\\'),
                Just('\n'),
                any::<char>()
            ],
            0..40,
        )
        .prop_map(|chars| chars.into_iter().collect())
    }

    fn tag() -> impl Strategy<Value = DiagnosticTag> {
        prop_oneof![
            Just(DiagnosticTag::Unnecessary),
            Just(DiagnosticTag::Deprecated),
            any::<u32>().prop_map(DiagnosticTag::Custom),
        ]
    }

    proptest! {
        #[test]
        fn estimate_is_at_least_the_serialized_length(
            text in escape_heavy(),
            tags in proptest::collection::vec(tag(), 0..6),
            related in 0usize..4,
            count in 1usize..4,
        ) {
            let list: Vec<_> = (0..count)
                .map(|_| rich_diagnostic(&text, tags.clone(), related))
                .collect();
            let estimate = cheap_size_estimate(&list).expect("no data, so estimable");
            prop_assert!(estimate >= serialized_len(&list).expect("serializes"));
        }
    }
}
