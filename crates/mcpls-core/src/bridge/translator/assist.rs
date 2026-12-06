//! Completions, signature help, and inlay hints handlers.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::time::Duration;

use lsp_types::CompletionTriggerKind;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::Translator;
use super::dto::{
    Completion, CompletionTrigger, CompletionsResult, InlayHintEntry, InlayHintsResult, Position,
    PositionRange, SignatureHelpResult, SignatureInfo, SignatureParameter, lsp_kind_to_u32,
};
use super::navigation::ItemBudget;
use super::positioned::Positioned;
use super::routing::{Capability, IndexingGate};
use crate::bridge::encoding::{LabelOffsets, PositionEncoding, ServerColumn, Utf16Column};
use crate::bridge::{ClientPath, Indexed};
use crate::config::ServerId;
use crate::error::{ErrorChain, Result};
use crate::lsp::LspClient;
use crate::redaction::Redactions;
use crate::util::truncate_string;

/// Convert LSP `Documentation` to a plain string.
fn extract_documentation(doc: lsp_types::Documentation) -> String {
    match doc {
        lsp_types::Documentation::String(s) => s,
        lsp_types::Documentation::MarkupContent(m) => m.value,
    }
}

/// Most documentation bytes kept for one completion item, signature or parameter.
const MAX_DOC_ITEM_BYTES: usize = 512;

/// Most documentation bytes one completion or signature help result carries,
/// not counting the truncation markers.
const MAX_DOC_BYTES_PER_CALL: usize = 16 * 1024;

/// Bounds the free text of one result (detail, documentation, insert text),
/// spending the per-call budget in the order the texts appear.
struct DocBudget<'a> {
    remaining: usize,
    truncated: bool,
    redactions: &'a Redactions,
}

impl<'a> DocBudget<'a> {
    const fn new(redactions: &'a Redactions) -> Self {
        Self {
            remaining: MAX_DOC_BYTES_PER_CALL,
            truncated: false,
            redactions,
        }
    }

    /// The text of `doc` cut to [`MAX_DOC_ITEM_BYTES`], or `None` once the
    /// budget is spent.
    fn admit(&mut self, doc: Option<lsp_types::Documentation>) -> Option<String> {
        self.admit_text(extract_documentation(doc?))
    }

    /// As [`Self::admit`], for plain text.
    fn admit_text(&mut self, mut text: String) -> Option<String> {
        // Before the cut: a secret split by it would escape the redaction of the response.
        self.redactions.redact_in_place(&mut text);
        let cut = (text.len() > MAX_DOC_ITEM_BYTES).then(|| cut_point(&text));
        let kept = cut.unwrap_or(text.len());
        let Some(remaining) = self.remaining.checked_sub(kept) else {
            self.remaining = 0;
            self.truncated = true;
            return None;
        };
        self.remaining = remaining;
        self.truncated |= cut.is_some();
        Some(truncate_string(text, kept))
    }

    /// `text` whole, or `None` when it holds a secret, exceeds
    /// [`MAX_DOC_ITEM_BYTES`] or the budget is spent: text to insert is never
    /// cut or masked, because either would make it wrong.
    fn admit_whole(&mut self, text: String) -> Option<String> {
        if matches!(self.redactions.apply(&text), Cow::Owned(_)) {
            return None;
        }
        let remaining = (text.len() <= MAX_DOC_ITEM_BYTES)
            .then(|| self.remaining.checked_sub(text.len()))
            .flatten();
        let Some(remaining) = remaining else {
            self.truncated = true;
            return None;
        };
        self.remaining = remaining;
        Some(text)
    }
}

/// Where to cut an over-long `text`: its last blank line in the second half of
/// the item cap, else the last character boundary within the cap.
fn cut_point(text: &str) -> usize {
    let end = text.floor_char_boundary(MAX_DOC_ITEM_BYTES);
    text[..end]
        .rfind("\n\n")
        .filter(|&blank| blank >= MAX_DOC_ITEM_BYTES / 2)
        .unwrap_or(end)
}

/// Most completion items returned per call, for every server.
///
/// Servers that leave filtering to the client (tsserver returns every global
/// at an identifier position) can answer with thousands of items, which would
/// fill an agent's context.
pub(super) const MAX_COMPLETION_ITEMS: usize = 100;

/// Most characters of the typed prefix used for ranking, counted back from the
/// cursor, so a hostile line cannot make ranking cost items times line length.
const MAX_PREFIX_CHARS: usize = 256;

/// How well an item matches the identifier typed before the cursor; the
/// declaration order is the ranking order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PrefixMatch {
    Prefix,
    Subsequence,
    None,
}

impl PrefixMatch {
    /// Compares case-insensitively, as editors filter completions; `prefix`
    /// must already be lowercase (see [`fold_prefix`]).
    fn of(prefix: &str, candidate: &str) -> Self {
        let candidate = candidate.to_lowercase();
        if candidate.starts_with(prefix) {
            return Self::Prefix;
        }
        let mut remaining = candidate.chars();
        if prefix
            .chars()
            .all(|typed| remaining.any(|candidate_char| candidate_char == typed))
        {
            Self::Subsequence
        } else {
            Self::None
        }
    }
}

/// The last [`MAX_PREFIX_CHARS`] characters of `prefix`, lowercased once for
/// all items.
fn fold_prefix(prefix: &str) -> String {
    let skipped = prefix.chars().count().saturating_sub(MAX_PREFIX_CHARS);
    prefix
        .chars()
        .skip(skipped)
        .collect::<String>()
        .to_lowercase()
}

fn is_identifier_char(character: char) -> bool {
    character.is_alphanumeric() || matches!(character, '_' | '$')
}

/// The identifier characters directly before the cursor, where
/// `utf16_column` is the 0-based cursor column in UTF-16 units.
fn typed_prefix(line: &str, utf16_column: Utf16Column) -> &str {
    let end = utf16_column.byte_offset_in(line).unwrap_or(line.len());
    let before = &line[..end];
    let start = before
        .char_indices()
        .rev()
        .take_while(|(_, character)| is_identifier_char(*character))
        .last()
        .map_or(before.len(), |(index, _)| index);
    &before[start..]
}

/// Keeps at most [`MAX_COMPLETION_ITEMS`] items, ranking by [`PrefixMatch`]
/// against `prefix` and then by `sortText` (else label) before the cut, so a
/// match for what was typed survives. At or under the cap the server's order
/// is untouched. The flag is set only when this cut dropped items.
fn cap_completions(
    mut items: Vec<lsp_types::CompletionItem>,
    prefix: &str,
) -> (Vec<lsp_types::CompletionItem>, bool) {
    if items.len() <= MAX_COMPLETION_ITEMS {
        return (items, false);
    }
    let prefix = fold_prefix(prefix);
    items.sort_by_cached_key(|item| {
        let filter = item.filter_text.as_deref().unwrap_or(&item.label);
        let rank = item.sort_text.as_deref().unwrap_or(&item.label);
        (PrefixMatch::of(&prefix, filter), rank.to_owned())
    });
    items.truncate(MAX_COMPLETION_ITEMS);
    (items, true)
}

/// Most top-ranked completion items resolved per call.
const MAX_COMPLETION_RESOLVES: usize = 5;

/// Time all of a call's `completionItem/resolve` requests share.
const COMPLETION_RESOLVE_BUDGET: Duration = Duration::from_secs(2);

fn has_additional_edits(item: &lsp_types::CompletionItem) -> bool {
    item.additional_text_edits
        .as_ref()
        .is_some_and(|edits| !edits.is_empty())
}

/// Takes what a resolved item adds; edits the item already carried win.
fn merge_resolved(item: &mut lsp_types::CompletionItem, resolved: lsp_types::CompletionItem) {
    item.detail = resolved.detail.or_else(|| item.detail.take());
    item.documentation = resolved.documentation.or_else(|| item.documentation.take());
    if !has_additional_edits(item) {
        item.additional_text_edits = resolved.additional_text_edits;
    }
}

/// Resolves the first [`MAX_COMPLETION_RESOLVES`] items without documentation
/// concurrently, within [`COMPLETION_RESOLVE_BUDGET`] in total, and merges
/// what the server returns.
///
/// Returns the indices of the items that could have been resolved but were
/// not: beyond the cap, failed or out of time.
async fn resolve_completions(
    items: &mut [lsp_types::CompletionItem],
    client: &LspClient,
    server_id: &ServerId,
) -> Vec<u32> {
    let mut candidates = items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.documentation.is_none())
        .map(|(index, _)| index);
    let selected: Vec<usize> = candidates.by_ref().take(MAX_COMPLETION_RESOLVES).collect();
    let mut unresolved: BTreeSet<usize> = candidates.collect();

    let mut tasks = JoinSet::new();
    for &index in &selected {
        let Some(item) = items.get(index).cloned() else {
            continue;
        };
        let client = client.clone();
        tasks.spawn(async move {
            let outcome = client
                .request_typed::<lsp_types::CompletionResolveRequest>(
                    item,
                    COMPLETION_RESOLVE_BUDGET,
                )
                .await;
            (index, outcome)
        });
    }
    let mut finished = Vec::new();
    let in_time = timeout(COMPLETION_RESOLVE_BUDGET, async {
        while let Some(joined) = tasks.join_next().await {
            finished.push(joined);
        }
    })
    .await;
    if in_time.is_err() {
        tracing::debug!(%server_id, "completionItem/resolve budget spent, returning the rest unresolved");
    }

    let mut resolved = BTreeSet::new();
    for joined in finished {
        match joined {
            Ok((index, Ok(item))) => {
                if let Some(slot) = items.get_mut(index) {
                    merge_resolved(slot, item);
                    resolved.insert(index);
                }
            }
            Ok((index, Err(err))) => {
                tracing::warn!(
                    %server_id,
                    index,
                    error = %ErrorChain(&err),
                    "completionItem/resolve failed, returning the item unresolved"
                );
            }
            Err(join_err) => {
                tracing::warn!(
                    %server_id,
                    error = %join_err,
                    "completionItem/resolve task failed, returning the item unresolved"
                );
            }
        }
    }
    unresolved.extend(
        selected
            .into_iter()
            .filter(|index| !resolved.contains(index)),
    );
    unresolved
        .into_iter()
        .filter_map(|index| u32::try_from(index).ok())
        .collect()
}

/// The range the text edit of `item` replaces; for an insert-replace edit, its
/// `insert` range. `None` when the text does not come from a text edit.
fn text_edit_range(item: &lsp_types::CompletionItem) -> Option<(lsp_types::Range, EditText)> {
    if item.insert_text_format == Some(lsp_types::InsertTextFormat::Snippet) {
        return None;
    }
    let (range, new_text) = match item.text_edit.as_ref()? {
        lsp_types::CompletionItemTextEdit::TextEdit(edit) => (edit.range, &edit.new_text),
        lsp_types::CompletionItemTextEdit::InsertReplaceEdit(edit) => (edit.insert, &edit.new_text),
    };
    let text = if *new_text == item.label {
        EditText::Label
    } else {
        EditText::Other
    };
    Some((range, text))
}

/// What a text edit inserts, which decides where a client reads it from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditText {
    /// The label, so `insert_text` is omitted.
    Label,
    /// Something else, which the client needs as `insert_text`.
    Other,
}

/// Takes the text the server would insert for `item`: `textEdit.newText`,
/// else `insertText`; `None` for a snippet or when it only repeats the label.
fn insert_text_of(item: &mut lsp_types::CompletionItem) -> Option<String> {
    if item.insert_text_format == Some(lsp_types::InsertTextFormat::Snippet) {
        return None;
    }
    let text = match item.text_edit.take() {
        Some(lsp_types::CompletionItemTextEdit::TextEdit(edit)) => edit.new_text,
        Some(lsp_types::CompletionItemTextEdit::InsertReplaceEdit(edit)) => edit.new_text,
        None => item.insert_text.take()?,
    };
    (text != item.label).then_some(text)
}

/// Most parameters kept per signature; the rest are dropped (logged).
const MAX_SIGNATURE_PARAMETERS: usize = 256;

/// Total resolved tuple-label bytes allowed per signature, as a multiple of
/// the signature label's length: generous enough for overlapping or repeated
/// spans (variadic or default-value ranges), bounded against amplification.
const RESOLVED_LABEL_BUDGET_MULTIPLE: usize = 4;

/// Pairs a wire offset pair with the negotiated encoding it is expressed in.
const fn label_columns(
    (start, end): (u32, u32),
    encoding: PositionEncoding,
) -> (ServerColumn, ServerColumn) {
    (
        ServerColumn::new(start, encoding),
        ServerColumn::new(end, encoding),
    )
}

/// Converts a signature's LSP parameters to their MCP form, resolving
/// offset-pair labels against `signature_label` in `encoding`'s code units.
///
/// An offset pair that cannot be resolved exactly yields `label: None`
/// (logged) rather than a wrong or raw `[start,end]` label (#511). The
/// requested offsets are resolved in one pass per signature, the parameter
/// count is capped at [`MAX_SIGNATURE_PARAMETERS`], and the resolved bytes in
/// total are capped at [`RESOLVED_LABEL_BUDGET_MULTIPLE`] times the label's
/// length, so many overlapping pairs cannot amplify one response.
fn signature_parameters(
    params: Vec<lsp_types::ParameterInformation>,
    signature_label: &str,
    encoding: PositionEncoding,
    docs: &mut DocBudget<'_>,
) -> Vec<SignatureParameter> {
    if params.len() > MAX_SIGNATURE_PARAMETERS {
        tracing::warn!(
            reported = params.len(),
            cap = MAX_SIGNATURE_PARAMETERS,
            "signature parameter count exceeds the cap; truncating"
        );
    }
    let offsets = LabelOffsets::new(
        signature_label,
        params
            .iter()
            .take(MAX_SIGNATURE_PARAMETERS)
            .filter_map(|p| match p.label {
                lsp_types::ParameterInformationLabel::Tuple(pair) => {
                    Some(<[ServerColumn; 2]>::from(label_columns(pair, encoding)))
                }
                lsp_types::ParameterInformationLabel::String(_) => None,
            })
            .flatten(),
    );
    let mut resolved_budget = signature_label
        .len()
        .saturating_mul(RESOLVED_LABEL_BUDGET_MULTIPLE);
    params
        .into_iter()
        .take(MAX_SIGNATURE_PARAMETERS)
        .map(|param| {
            let label = match param.label {
                lsp_types::ParameterInformationLabel::String(s) => Some(s),
                lsp_types::ParameterInformationLabel::Tuple((start, end)) => {
                    let (from, to) = label_columns((start, end), encoding);
                    let resolved = offsets
                        .substring(from, to)
                        .filter(|text| text.len() <= resolved_budget);
                    if let Some(text) = resolved {
                        resolved_budget = resolved_budget.saturating_sub(text.len());
                    } else {
                        tracing::warn!(
                            start,
                            end,
                            encoding = encoding.as_str(),
                            "signature parameter label offsets do not resolve within the \
                             signature label; omitting the label"
                        );
                    }
                    resolved.map(str::to_string)
                }
            };
            SignatureParameter {
                label,
                documentation: docs.admit(param.documentation),
            }
        })
        .collect()
}

impl Translator {
    /// Handle completions request.
    ///
    /// # Errors
    ///
    /// Returns an error if the LSP request fails, the file cannot be opened, the routed server
    /// does not advertise `completionProvider` support, or the server is
    /// still indexing the workspace (see `wait_for_indexing_ready`).
    pub async fn handle_completions(
        &self,
        file_path: ClientPath,
        position: Position,
        trigger: Option<CompletionTrigger>,
    ) -> Result<CompletionsResult> {
        let context = trigger.map(|trigger_char| lsp_types::CompletionContext {
            trigger_kind: CompletionTriggerKind::TriggerCharacter,
            trigger_character: Some(trigger_char.into_string()),
        });

        let Positioned {
            result: response,
            ctx,
            doc,
        } = self
            .position_request::<lsp_types::CompletionRequest>(
                &file_path,
                position,
                IndexingGate::Required(Capability::Completions),
                context,
            )
            .await?;

        let items = match response {
            Some(lsp_types::CompletionResponse::CompletionItemList(items)) => items,
            Some(lsp_types::CompletionResponse::CompletionList(list)) => list.items,
            None => vec![],
        };

        let prefix = self
            .document_tracker
            .line_text(doc.path(), position.lsp_line())
            .map_or_default(|line| typed_prefix(&line, position.lsp_character()).to_owned());
        let (mut items, capped) = cap_completions(items, &prefix);

        let unresolved_items = if self.completion_resolve_supported(doc.server_id()) {
            resolve_completions(&mut items, doc.client(), doc.server_id()).await
        } else {
            Vec::new()
        };

        let redactions = self.server_text_redactions();
        let mut docs = DocBudget::new(&redactions);
        let uri = doc.uri();
        let mut completions = Vec::with_capacity(items.len());
        for mut item in items {
            let edit_range = text_edit_range(&item);
            let insert_text = insert_text_of(&mut item).and_then(|text| docs.admit_whole(text));
            let replace_range = match edit_range {
                Some((range, text)) if text == EditText::Label || insert_text.is_some() => {
                    Some(ctx.normalize_range(uri, range).await)
                }
                _ => None,
            };
            completions.push(Completion {
                additional_edits: has_additional_edits(&item),
                label: item.label,
                kind: item.kind.map(lsp_kind_to_u32),
                detail: item.detail.and_then(|detail| docs.admit_text(detail)),
                insert_text,
                replace_range,
                documentation: docs.admit(item.documentation),
            });
        }
        let items = completions;

        Ok(CompletionsResult {
            items,
            truncated: capped || docs.truncated,
            unresolved_items,
            positions_degraded: ctx.positions_degraded(),
        })
    }

    /// Handle signature help request (`textDocument/signatureHelp`).
    ///
    /// Returns parameter signatures and documentation while typing a function call.
    /// `context` is omitted (None) — the server infers trigger state from position.
    ///
    /// # Errors
    ///
    /// Returns an error if the LSP request fails, the file cannot be opened,
    /// or the routed server does not advertise `signatureHelpProvider` support.
    pub async fn handle_signature_help(
        &self,
        file_path: ClientPath,
        position: Position,
    ) -> Result<Indexed<SignatureHelpResult>> {
        let Positioned {
            result:
                Indexed {
                    result: response,
                    indexing,
                },
            ctx,
            doc: _doc,
        } = self
            .disclosed_position_request::<lsp_types::SignatureHelpRequest>(&file_path, position, ())
            .await?;

        let redactions = self.server_text_redactions();
        let mut docs = DocBudget::new(&redactions);
        let (signatures, active_signature, active_parameter) = match response {
            Some(sig_help) => (
                sig_help
                    .signatures
                    .into_iter()
                    .map(|sig| {
                        let documentation = docs.admit(sig.documentation);
                        SignatureInfo {
                            parameters: signature_parameters(
                                sig.parameters.unwrap_or_default(),
                                &sig.label,
                                ctx.encoding,
                                &mut docs,
                            ),
                            documentation,
                            label: sig.label,
                        }
                    })
                    .collect(),
                sig_help.active_signature,
                sig_help.active_parameter.and_then(|ap| match ap {
                    lsp_types::ActiveParameter::Int(n) => Some(n),
                    lsp_types::ActiveParameter::Null => None,
                }),
            ),
            None => (vec![], None, None),
        };
        let result = SignatureHelpResult {
            signatures,
            active_signature,
            active_parameter,
            truncated: docs.truncated,
            positions_degraded: ctx.positions_degraded(),
        };

        Ok(Indexed::new(result, indexing))
    }

    /// Handle inlay hints request (`textDocument/inlayHint`).
    ///
    /// Returns inferred type and parameter annotations the editor would render inline.
    /// Output positions are in MCP 1-based form.
    ///
    /// # Errors
    ///
    /// Returns an error if the LSP request fails, the file cannot be opened,
    /// or the routed server does not advertise `inlayHintProvider` support.
    pub async fn handle_inlay_hints(
        &self,
        file_path: ClientPath,
        range: PositionRange,
    ) -> Result<Indexed<InlayHintsResult>> {
        let Positioned {
            result:
                Indexed {
                    result: response,
                    indexing,
                },
            ctx,
            doc,
        } = self
            .disclosed_range_request::<lsp_types::InlayHintRequest>(&file_path, range, ())
            .await?;
        let uri = doc.uri();

        let mut budget = ItemBudget::new();
        let lsp_hints = budget.admit(response.unwrap_or_default());
        let mut hints = Vec::with_capacity(lsp_hints.len());
        for hint in lsp_hints {
            let position = ctx.to_mcp(uri, hint.position).await;
            let label = match hint.label {
                lsp_types::Label::String(s) => s,
                lsp_types::Label::InlayHintLabelPartList(parts) => {
                    parts.into_iter().map(|p| p.value).collect::<String>()
                }
            };
            let tooltip = hint.tooltip.map(|t| match t {
                lsp_types::Tooltip::String(s) => s,
                lsp_types::Tooltip::MarkupContent(m) => m.value,
            });
            hints.push(InlayHintEntry {
                position,
                label,
                kind: hint.kind.map(lsp_kind_to_u32),
                padding_left: hint.padding_left,
                padding_right: hint.padding_right,
                tooltip,
            });
        }

        Ok(Indexed::new(
            InlayHintsResult {
                hints,
                truncated: budget.truncated(),
                positions_degraded: ctx.positions_degraded(),
            },
            indexing,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::{assert_matches, fs};

    use super::*;
    use crate::bridge::IndexingSignal;
    use crate::bridge::translator::testing::*;
    use crate::config::ServerId;
    use crate::error::Error;
    use crate::test_lsp::client_path;

    /// End-to-end: `handle_completions` must surface
    /// `Error::WorkspaceIndexing` -- not an empty result -- while the routed
    /// server is still `Loading`, without reaching the fake LSP server.
    #[tokio::test(start_paused = true)]
    async fn test_handle_completions_returns_workspace_indexing_error_when_loading() {
        use std::sync::Arc;

        use tempfile::TempDir;
        use tokio::sync::Mutex;

        use crate::bridge::NotificationCache;
        use crate::config::ServerId;

        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities {
            completion_provider: Some(lsp_types::CompletionOptions::default()),
            ..Default::default()
        };
        let (translator, _server) = translator_with_capabilities(&dir, &server_id, caps);

        let cache = Arc::new(Mutex::new(NotificationCache::new()));
        cache.lock().await.observe_indexing_signal(
            &server_id,
            "experimental/serverStatus",
            Some(&serde_json::json!({"quiescent": false})),
        );
        let translator = translator.reconfigured(|builder| builder.with_notification_cache(cache));

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}").unwrap();

        let err = translator
            .handle_completions(
                client_path(path.to_string_lossy().into_owned()),
                Position::at(1, 1),
                None,
            )
            .await
            .unwrap_err();

        assert_matches!(
            err,
            Error::WorkspaceIndexing { server_id: id, .. } if id == server_id
        );
    }

    /// Companion: when the cache reports `Ready`, `handle_completions` must
    /// dispatch normally.
    #[tokio::test]
    async fn test_handle_completions_dispatches_when_indexing_ready() {
        use std::sync::Arc;

        use tempfile::TempDir;
        use tokio::io::BufReader;
        use tokio::sync::Mutex;

        use crate::bridge::NotificationCache;
        use crate::config::ServerId;

        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities {
            completion_provider: Some(lsp_types::CompletionOptions::default()),
            ..Default::default()
        };
        let (translator, mut server) = translator_with_capabilities(&dir, &server_id, caps);

        let cache = Arc::new(Mutex::new(NotificationCache::new()));
        cache.lock().await.observe_indexing_signal(
            &server_id,
            "experimental/serverStatus",
            Some(&serde_json::json!({"quiescent": true})),
        );
        let translator = translator.reconfigured(|builder| builder.with_notification_cache(cache));

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}").unwrap();

        let handle = {
            let translator = Arc::clone(&translator);
            let path = path.to_string_lossy().to_string();
            tokio::spawn(async move {
                translator
                    .handle_completions(client_path(path), Position::at(1, 1), None)
                    .await
            })
        };

        let mut wire = BufReader::new(&mut server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let request = read_framed_message(&mut wire).await;
        assert_eq!(request["method"], "textDocument/completion");

        write_response(
            &mut server.read_half_stdin,
            &request["id"],
            serde_json::json!([]),
        )
        .await;

        let result = handle.await.unwrap().unwrap();
        assert!(result.items.is_empty());
    }

    /// #467 M2/tester gap 1: exercises the actual `handle_inlay_hints`
    /// conversion site (`assist.rs:266`, not just the bare `lsp_kind_to_u32`
    /// helper) with a `kind` value above `u8::MAX` -- the old `Option<u8>`
    /// roundtrip silently dropped this to `None`.
    #[tokio::test]
    async fn test_handle_inlay_hints_preserves_custom_kind_above_u8_range() {
        use std::sync::Arc;

        use tempfile::TempDir;
        use tokio::io::BufReader;

        use crate::bridge::translator::testing::pos;
        use crate::config::ServerId;

        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities {
            inlay_hint_provider: Some(lsp_types::InlayHintProvider::Bool(true)),
            ..Default::default()
        };
        let (translator, mut server) = translator_with_capabilities(&dir, &server_id, caps);

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}\n").unwrap();

        let handle = {
            let translator = Arc::clone(&translator);
            let path = path.to_string_lossy().to_string();
            tokio::spawn(async move {
                translator
                    .handle_inlay_hints(client_path(path), span(pos(1, 1), pos(1, 13)))
                    .await
            })
        };

        let mut wire = BufReader::new(&mut server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let request = read_framed_message(&mut wire).await;
        assert_eq!(request["method"], "textDocument/inlayHint");

        write_response(
            &mut server.read_half_stdin,
            &request["id"],
            serde_json::json!([{
                "position": {"line": 0, "character": 5},
                "label": "custom",
                "kind": 300,
            }]),
        )
        .await;

        let result = handle.await.unwrap().unwrap().result;
        assert_eq!(result.hints.len(), 1);
        assert_eq!(
            result.hints[0].kind,
            Some(300u32),
            "a custom InlayHintKind above u8::MAX must not be truncated or dropped"
        );
    }

    async fn inlay_hints_with_response(count: usize) -> InlayHintsResult {
        use std::sync::Arc;

        use tempfile::TempDir;
        use tokio::io::BufReader;

        use crate::bridge::translator::testing::pos;
        use crate::config::ServerId;

        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities {
            inlay_hint_provider: Some(lsp_types::InlayHintProvider::Bool(true)),
            ..Default::default()
        };
        let (translator, mut server) = translator_with_capabilities(&dir, &server_id, caps);

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}\n").unwrap();

        let handle = {
            let translator = Arc::clone(&translator);
            let path = path.to_string_lossy().to_string();
            tokio::spawn(async move {
                translator
                    .handle_inlay_hints(client_path(path), span(pos(1, 1), pos(1, 13)))
                    .await
            })
        };

        let mut wire = BufReader::new(&mut server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let request = read_framed_message(&mut wire).await;
        assert_eq!(request["method"], "textDocument/inlayHint");

        let hints: Vec<_> = (0..count)
            .map(|_| serde_json::json!({"position": {"line": 0, "character": 5}, "label": "h"}))
            .collect();
        write_response(
            &mut server.read_half_stdin,
            &request["id"],
            serde_json::Value::Array(hints),
        )
        .await;

        handle.await.unwrap().unwrap().result
    }

    /// #487: inlay hints beyond `MAX_NORMALIZED_LOCATIONS` are dropped and
    /// reported via `truncated`.
    #[tokio::test]
    async fn test_handle_inlay_hints_caps_item_count_and_reports_truncation() {
        use crate::bridge::translator::navigation::MAX_NORMALIZED_LOCATIONS;

        let result = inlay_hints_with_response(MAX_NORMALIZED_LOCATIONS + 500).await;
        assert_eq!(result.hints.len(), MAX_NORMALIZED_LOCATIONS);
        assert!(result.truncated);
    }

    /// #487: exactly `MAX_NORMALIZED_LOCATIONS` hints is not truncation.
    #[tokio::test]
    async fn test_handle_inlay_hints_at_cap_is_not_truncated() {
        use crate::bridge::translator::navigation::MAX_NORMALIZED_LOCATIONS;

        let result = inlay_hints_with_response(MAX_NORMALIZED_LOCATIONS).await;
        assert_eq!(result.hints.len(), MAX_NORMALIZED_LOCATIONS);
        assert!(!result.truncated);
    }

    async fn utf8_degradation(
        content: &str,
        line: u32,
        character: u32,
        method: &str,
        response: serde_json::Value,
    ) -> serde_json::Value {
        use std::sync::Arc;

        use tempfile::TempDir;
        use tokio::io::BufReader;

        use crate::config::ServerId;

        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities {
            completion_provider: Some(lsp_types::CompletionOptions::default()),
            signature_help_provider: Some(lsp_types::SignatureHelpOptions::default()),
            ..Default::default()
        };
        let (translator, mut server) = translator_with_capabilities_and_encoding(
            &dir,
            &server_id,
            caps,
            lsp_types::PositionEncodingKind::UTF8,
        );
        let path = dir.path().join("main.rs");
        fs::write(&path, content).unwrap();

        let handle = {
            let translator = Arc::clone(&translator);
            let path = path.to_string_lossy().to_string();
            let method = method.to_string();
            tokio::spawn(async move {
                if method == "textDocument/completion" {
                    translator
                        .handle_completions(client_path(path), pos(line, character), None)
                        .await
                        .map(|r| serde_json::to_value(r).unwrap())
                } else {
                    translator
                        .handle_signature_help(client_path(path), pos(line, character))
                        .await
                        .map(|r| serde_json::to_value(r).unwrap())
                }
            })
        };

        let mut wire = BufReader::new(&mut server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let request = read_framed_message(&mut wire).await;
        assert_eq!(request["method"], method);
        write_response(&mut server.read_half_stdin, &request["id"], response).await;

        handle.await.unwrap().unwrap()
    }

    /// S1 regression: the empty line after a final newline is a real LSP
    /// line, so column 1 on it converts exactly and must not be flagged.
    #[tokio::test]
    async fn test_handle_completions_trailing_empty_line_is_not_degraded() {
        let wire = utf8_degradation(
            "fn main() {}\n",
            2,
            1,
            "textDocument/completion",
            serde_json::json!([]),
        )
        .await;
        assert!(wire.get("positions_degraded").is_none());
    }

    fn completion_item(label: &str) -> lsp_types::CompletionItem {
        lsp_types::CompletionItem {
            label: label.to_owned(),
            ..Default::default()
        }
    }

    fn labels(items: &[lsp_types::CompletionItem]) -> Vec<&str> {
        items.iter().map(|item| item.label.as_str()).collect()
    }

    /// 300 items, the one matching the typed `getEl` sorting last by label.
    fn flooded_items() -> Vec<lsp_types::CompletionItem> {
        (0..299)
            .map(|index| completion_item(&format!("A{index:03}")))
            .chain([completion_item("getElementById")])
            .collect()
    }

    #[test]
    fn test_cap_keeps_the_typed_prefix_match_that_sorts_last() {
        let (items, truncated) = cap_completions(flooded_items(), "getEl");
        assert!(truncated);
        assert_eq!(items.len(), MAX_COMPLETION_ITEMS);
        assert_eq!(items[0].label, "getElementById");
    }

    #[test]
    fn test_cap_ranks_subsequence_above_non_match_and_prefix_above_both() {
        let mut items: Vec<_> = (0..120)
            .map(|i| completion_item(&format!("a{i:03}")))
            .collect();
        items.push(completion_item("gxexteyl"));
        items.push(completion_item("getElement"));
        let (items, _) = cap_completions(items, "getEl");
        assert_eq!(&labels(&items)[..2], ["getElement", "gxexteyl"]);
    }

    #[test]
    fn test_cap_with_empty_prefix_keeps_stable_sort_text_order() {
        let items: Vec<_> = (0..150)
            .map(|index| lsp_types::CompletionItem {
                label: format!("z{index}"),
                sort_text: Some(format!("{:03}", 149 - index)),
                ..Default::default()
            })
            .collect();
        let (items, truncated) = cap_completions(items, "");
        assert!(truncated);
        assert_eq!(items[0].label, "z149");
        assert_eq!(items[99].label, "z50");
    }

    #[test]
    fn test_cap_matches_on_filter_text_before_label() {
        let mut items = flooded_items();
        items[299] = lsp_types::CompletionItem {
            label: "shown".to_owned(),
            filter_text: Some("getElementById".to_owned()),
            ..Default::default()
        };
        let (items, _) = cap_completions(items, "getEl");
        assert_eq!(items[0].label, "shown");
    }

    #[test]
    fn test_cap_at_the_limit_keeps_server_order_unflagged() {
        let items: Vec<_> = (0..MAX_COMPLETION_ITEMS)
            .rev()
            .map(|index| completion_item(&format!("m{index:03}")))
            .collect();
        let before = labels(&items).join(",");
        let (items, truncated) = cap_completions(items, "zzz");
        assert!(!truncated);
        assert_eq!(labels(&items).join(","), before);
    }

    #[test]
    fn test_a_huge_prefix_is_bounded_and_folded_once() {
        let huge = "A".repeat(1_000_000);
        let folded = fold_prefix(&huge);
        assert_eq!(folded.chars().count(), MAX_PREFIX_CHARS);
        assert!(folded.chars().all(|character| character == 'a'));

        let (items, truncated) = cap_completions(flooded_items(), &huge);
        assert!(truncated);
        assert_eq!(items.len(), MAX_COMPLETION_ITEMS);
    }

    #[test]
    fn test_fold_prefix_keeps_the_characters_nearest_the_cursor() {
        let prefix = format!("{}GetEl", "x".repeat(MAX_PREFIX_CHARS));
        let folded = fold_prefix(&prefix);
        assert!(folded.ends_with("getel"));
        assert_eq!(folded.chars().count(), MAX_PREFIX_CHARS);
    }

    #[test]
    fn test_typed_prefix_counts_surrogate_pairs_as_two_units() {
        assert_eq!(
            typed_prefix("\u{1D431}y", Utf16Column::new(3)),
            "\u{1D431}y"
        );
        assert_eq!(typed_prefix("\u{1D431}y", Utf16Column::new(2)), "\u{1D431}");
        assert_eq!(typed_prefix("ab\u{1D11E}cd", Utf16Column::new(6)), "cd");
    }

    #[test]
    fn test_typed_prefix_column_inside_a_surrogate_pair_does_not_panic() {
        assert_eq!(typed_prefix("\u{1D11E}ab", Utf16Column::new(1)), "");
        assert_eq!(typed_prefix("a\u{1D11E}", Utf16Column::new(2)), "");
        assert_eq!(typed_prefix("\u{1D431}y", Utf16Column::new(1)), "\u{1D431}");
    }

    #[test]
    fn test_typed_prefix_walks_back_over_identifier_characters() {
        assert_eq!(typed_prefix("doc.getEl", Utf16Column::new(9)), "getEl");
        assert_eq!(typed_prefix("  $my_var1", Utf16Column::new(10)), "$my_var1");
        assert_eq!(typed_prefix("foo(", Utf16Column::new(4)), "");
        assert_eq!(typed_prefix("abc def", Utf16Column::new(3)), "abc");
        assert_eq!(typed_prefix("abc", Utf16Column::new(99)), "abc");
        assert_eq!(typed_prefix("", Utf16Column::new(0)), "");
        assert_eq!(typed_prefix("𝄞x ab", Utf16Column::new(6)), "ab");
    }

    #[tokio::test]
    async fn test_handle_completions_over_the_cap_ranks_by_the_typed_prefix() {
        let items: Vec<_> = flooded_items()
            .into_iter()
            .map(|item| serde_json::json!({"label": item.label}))
            .collect();
        let wire = utf8_degradation(
            "doc.getEl",
            1,
            10,
            "textDocument/completion",
            serde_json::Value::Array(items),
        )
        .await;
        assert_eq!(wire["truncated"], true);
        assert_eq!(
            wire["items"].as_array().unwrap().len(),
            MAX_COMPLETION_ITEMS
        );
        assert_eq!(wire["items"][0]["label"], "getElementById");
    }

    /// #641: a line past the end is rejected before any request, so it can no
    /// longer reach the request-degradation path.
    #[tokio::test]
    async fn test_handle_completions_and_signature_help_line_past_eof_are_rejected() {
        use tempfile::TempDir;

        use crate::config::ServerId;

        let dir = TempDir::new().unwrap();
        let caps = lsp_types::ServerCapabilities {
            completion_provider: Some(lsp_types::CompletionOptions::default()),
            signature_help_provider: Some(lsp_types::SignatureHelpOptions::default()),
            ..Default::default()
        };
        let (translator, _server) = translator_with_capabilities_and_encoding(
            &dir,
            &ServerId::from_static("rust"),
            caps,
            lsp_types::PositionEncodingKind::UTF8,
        );
        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}").unwrap();
        let file = || client_path(path.to_string_lossy().into_owned());

        let completions = translator.handle_completions(file(), pos(5, 3), None).await;
        assert_matches!(completions, Err(Error::PositionBeyondDocument { .. }));
        let signature = translator.handle_signature_help(file(), pos(5, 3)).await;
        assert_matches!(signature, Err(Error::PositionBeyondDocument { .. }));
    }

    #[tokio::test]
    async fn test_handle_signature_help_in_range_position_is_not_degraded() {
        let wire = utf8_degradation(
            "fn main() {}",
            1,
            4,
            "textDocument/signatureHelp",
            serde_json::Value::Null,
        )
        .await;
        assert!(wire.get("positions_degraded").is_none());
    }

    fn tuple_param(start: u32, end: u32) -> lsp_types::ParameterInformation {
        lsp_types::ParameterInformation {
            label: lsp_types::ParameterInformationLabel::Tuple((start, end)),
            documentation: None,
        }
    }

    fn parameters_of(
        params: Vec<lsp_types::ParameterInformation>,
        label: &str,
        encoding: PositionEncoding,
    ) -> Vec<SignatureParameter> {
        let redactions = Redactions::default();
        signature_parameters(params, label, encoding, &mut DocBudget::new(&redactions))
    }

    fn one_param(
        param: lsp_types::ParameterInformation,
        label: &str,
        encoding: PositionEncoding,
    ) -> SignatureParameter {
        parameters_of(vec![param], label, encoding).pop().unwrap()
    }

    /// #511: tuple offsets are in the negotiated encoding's units, so the
    /// same parameter resolves to the same substring under each of them.
    #[test]
    fn test_signature_parameter_tuple_label_resolves_per_encoding() {
        let label = "é𝄞(a: u8)";
        for (encoding, start, end) in [
            (PositionEncoding::Utf8, 7, 12),
            (PositionEncoding::Utf16, 4, 9),
            (PositionEncoding::Utf32, 3, 8),
        ] {
            let param = one_param(tuple_param(start, end), label, encoding);
            assert_eq!(param.label.as_deref(), Some("a: u8"), "{encoding:?}");
        }
    }

    /// #511: offsets that do not resolve exactly yield no label rather than a
    /// wrong substring or the raw pair.
    #[test]
    fn test_signature_parameter_invalid_tuple_offsets_yield_no_label() {
        let label = "é𝄞(a: u8)";
        for (encoding, start, end) in [
            (PositionEncoding::Utf16, 0, 99),
            (PositionEncoding::Utf16, 9, 4),
            (PositionEncoding::Utf16, 2, 4),
            (PositionEncoding::Utf8, 1, 3),
            (PositionEncoding::Utf32, 3, 99),
        ] {
            let param = one_param(tuple_param(start, end), label, encoding);
            assert_eq!(param.label, None, "{encoding:?} {start}..{end}");
        }
    }

    #[test]
    fn test_signature_parameter_string_label_passes_through() {
        let param = one_param(
            lsp_types::ParameterInformation {
                label: lsp_types::ParameterInformationLabel::String("a: u8".to_string()),
                documentation: None,
            },
            "f(a: u8)",
            PositionEncoding::Utf16,
        );
        assert_eq!(param.label.as_deref(), Some("a: u8"));
    }

    fn doc(text: impl Into<String>) -> lsp_types::Documentation {
        lsp_types::Documentation::String(text.into())
    }

    #[test]
    fn test_doc_budget_cuts_at_a_late_blank_line_and_marks_the_result() {
        let redactions = Redactions::default();
        let mut docs = DocBudget::new(&redactions);
        let head = "a".repeat(300);

        let kept = docs.admit(Some(doc(format!("{head}\n\n{}", "b".repeat(600)))));

        assert_eq!(kept, Some(format!("{head}... (truncated)")));
        assert!(docs.truncated);
    }

    #[test]
    fn test_doc_budget_ignores_an_early_blank_line() {
        let redactions = Redactions::default();
        let mut docs = DocBudget::new(&redactions);

        let kept = docs.admit(Some(doc(format!("a\n\n{}", "é".repeat(600)))));

        let kept = kept.unwrap();
        assert!(kept.starts_with("a\n\néé"));
        assert!(kept.len() <= MAX_DOC_ITEM_BYTES + "... (truncated)".len());
    }

    #[test]
    fn test_doc_budget_keeps_short_documentation_unmarked() {
        let redactions = Redactions::default();
        let mut docs = DocBudget::new(&redactions);

        assert_eq!(docs.admit(Some(doc("short"))), Some("short".to_owned()));
        assert_eq!(docs.admit(None), None);
        assert!(!docs.truncated);
    }

    #[test]
    fn test_doc_budget_redacts_before_cutting() {
        let secret = "s3cr3t-value-0123456789";
        let redactions = Redactions::new([("API_TOKEN".to_owned(), secret.to_owned())]);
        let mut docs = DocBudget::new(&redactions);
        let lead = "a".repeat(MAX_DOC_ITEM_BYTES - 8);

        let kept = docs
            .admit(Some(doc(format!("{lead}{secret}{lead}"))))
            .unwrap();

        assert!(!kept.contains("s3cr"), "{kept}");
    }

    #[test]
    fn test_doc_budget_omits_documentation_once_spent() {
        let redactions = Redactions::default();
        let mut docs = DocBudget::new(&redactions);

        let kept: Vec<_> = (0..100)
            .map(|_| docs.admit(Some(doc("d".repeat(9 * 1024)))))
            .collect();

        let admitted = MAX_DOC_BYTES_PER_CALL / MAX_DOC_ITEM_BYTES;
        assert!(kept[..admitted].iter().all(Option::is_some));
        assert!(kept[admitted..].iter().all(Option::is_none));
        assert_eq!(docs.admit(Some(doc("x"))), None);
        assert!(docs.truncated);
    }

    #[test]
    fn test_signature_help_budget_keeps_labels_and_cuts_documentation() {
        let label = format!("f({})", "p".repeat(2000));
        let params = vec![
            lsp_types::ParameterInformation {
                label: lsp_types::ParameterInformationLabel::String(label.clone()),
                documentation: Some(doc("d".repeat(9 * 1024))),
            };
            64
        ];

        let out = parameters_of(params, &label, PositionEncoding::Utf16);

        assert!(
            out.iter()
                .all(|p| p.label.as_deref() == Some(label.as_str()))
        );
        assert!(out[0].documentation.is_some());
        assert!(out[63].documentation.is_none());
    }

    #[test]
    fn test_signature_parameter_unresolved_label_is_omitted_when_serialized() {
        let param = one_param(tuple_param(5, 1), "abcdef", PositionEncoding::Utf16);
        let wire = serde_json::to_value(param).unwrap();
        assert!(wire.get("label").is_none());
    }

    /// Security L1: many parameters all spanning the whole label are capped in
    /// count and in total resolved bytes.
    #[test]
    fn test_signature_parameters_whole_label_pairs_are_bounded() {
        let label = "x".repeat(1000);
        let params = vec![tuple_param(0, 1000); MAX_SIGNATURE_PARAMETERS * 4];
        let out = parameters_of(params, &label, PositionEncoding::Utf16);
        assert_eq!(out.len(), MAX_SIGNATURE_PARAMETERS);
        let resolved: usize = out
            .iter()
            .filter_map(|p| p.label.as_ref())
            .map(String::len)
            .sum();
        assert!(
            resolved <= label.len() * RESOLVED_LABEL_BUDGET_MULTIPLE,
            "resolved {resolved} bytes"
        );
        assert_eq!(out[0].label.as_deref(), Some(label.as_str()));
        assert!(out[RESOLVED_LABEL_BUDGET_MULTIPLE].label.is_none());
    }

    /// Overlapping and repeated spans within the budget all resolve.
    #[test]
    fn test_signature_parameters_overlapping_ranges_resolve() {
        let label = "f(a, b, ...rest)";
        let params = vec![
            tuple_param(2, 3),
            tuple_param(2, 3),
            tuple_param(2, 15),
            tuple_param(8, 15),
        ];
        let out = parameters_of(params, label, PositionEncoding::Utf16);
        let labels: Vec<_> = out.iter().map(|p| p.label.as_deref()).collect();
        assert_eq!(
            labels,
            [Some("a"), Some("a"), Some("a, b, ...rest"), Some("...rest")]
        );
    }

    /// Answers `null` to the one request `call` makes while the cache tracks
    /// `quiescent`, and returns the indexing signal the handler reported.
    async fn indexing_signal_of<T, Fut>(
        caps: lsp_types::ServerCapabilities,
        method: &str,
        quiescent: Option<bool>,
        call: impl FnOnce(std::sync::Arc<Translator>, String) -> Fut + Send + 'static,
    ) -> IndexingSignal
    where
        T: Send + 'static,
        Fut: Future<Output = Result<Indexed<T>>> + Send + 'static,
    {
        use std::sync::Arc;

        use tempfile::TempDir;
        use tokio::io::BufReader;
        use tokio::sync::Mutex;

        use crate::bridge::NotificationCache;

        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, mut server) = translator_with_capabilities(&dir, &server_id, caps);

        let cache = Arc::new(Mutex::new(NotificationCache::new()));
        if let Some(quiescent) = quiescent {
            cache.lock().await.observe_indexing_signal(
                &server_id,
                "experimental/serverStatus",
                Some(&serde_json::json!({"quiescent": quiescent})),
            );
        }
        let translator = translator.reconfigured(|builder| builder.with_notification_cache(cache));

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}\n").unwrap();
        let path = path.to_string_lossy().into_owned();
        let handle = tokio::spawn(call(Arc::clone(&translator), path));

        let mut wire = BufReader::new(&mut server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let request = read_framed_message(&mut wire).await;
        assert_eq!(request["method"], method);
        write_response(
            &mut server.read_half_stdin,
            &request["id"],
            serde_json::Value::Null,
        )
        .await;

        handle.await.unwrap().unwrap().indexing
    }

    /// #668: every ungated name-resolving tool reports an index still loading,
    /// and stays silent for a ready or unsignalled server (`Unknown` is not
    /// evidence of indexing).
    #[tokio::test]
    async fn test_ungated_tools_report_indexing_only_while_loading() {
        use crate::bridge::translator::testing::{pos, span};

        let loading = IndexingSignal {
            indexing_in_progress: true,
        };
        for (quiescent, expected) in [
            (Some(false), loading),
            (Some(true), IndexingSignal::default()),
            (None, IndexingSignal::default()),
        ] {
            let call_hierarchy = lsp_types::ServerCapabilities {
                call_hierarchy_provider: Some(lsp_types::CallHierarchyProvider::Bool(true)),
                ..Default::default()
            };
            assert_eq!(
                indexing_signal_of(
                    call_hierarchy,
                    "textDocument/prepareCallHierarchy",
                    quiescent,
                    |t, path| async move {
                        t.handle_call_hierarchy_prepare(client_path(path), pos(1, 1))
                            .await
                    },
                )
                .await,
                expected,
                "prepare_call_hierarchy {quiescent:?}"
            );

            let type_hierarchy = lsp_types::ServerCapabilities {
                type_hierarchy_provider: Some(lsp_types::TypeHierarchyProvider::Bool(true)),
                ..Default::default()
            };
            assert_eq!(
                indexing_signal_of(
                    type_hierarchy,
                    "textDocument/prepareTypeHierarchy",
                    quiescent,
                    |t, path| async move {
                        t.handle_type_hierarchy_prepare(client_path(path), pos(1, 1))
                            .await
                    },
                )
                .await,
                expected,
                "prepare_type_hierarchy {quiescent:?}"
            );

            let signature_help = lsp_types::ServerCapabilities {
                signature_help_provider: Some(lsp_types::SignatureHelpOptions::default()),
                ..Default::default()
            };
            assert_eq!(
                indexing_signal_of(
                    signature_help,
                    "textDocument/signatureHelp",
                    quiescent,
                    |t, path| async move {
                        t.handle_signature_help(client_path(path), pos(1, 1)).await
                    },
                )
                .await,
                expected,
                "get_signature_help {quiescent:?}"
            );

            let inlay_hints = lsp_types::ServerCapabilities {
                inlay_hint_provider: Some(lsp_types::InlayHintProvider::Bool(true)),
                ..Default::default()
            };
            assert_eq!(
                indexing_signal_of(
                    inlay_hints,
                    "textDocument/inlayHint",
                    quiescent,
                    |t, path| async move {
                        t.handle_inlay_hints(client_path(path), span(pos(1, 1), pos(1, 13)))
                            .await
                    },
                )
                .await,
                expected,
                "get_inlay_hints {quiescent:?}"
            );
        }
    }
}

#[cfg(test)]
mod completion_detail_tests {
    use std::fs;
    use std::sync::Arc;

    use tempfile::TempDir;
    use tokio::io::BufReader;

    use super::*;
    use crate::bridge::translator::testing::*;
    use crate::config::ServerId;
    use crate::test_lsp::{client_path, read_framed_message, write_error_response, write_response};

    fn edit(text: &str) -> lsp_types::TextEdit {
        serde_json::from_value(serde_json::json!({
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}},
            "newText": text,
        }))
        .unwrap()
    }

    fn item(label: &str) -> lsp_types::CompletionItem {
        lsp_types::CompletionItem {
            label: label.to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn test_detail_is_redacted_then_cut_within_the_shared_budget() {
        let secret = "s3cr3t-value-0123456789";
        let redactions = Redactions::new([("API_TOKEN".to_owned(), secret.to_owned())]);
        let mut docs = DocBudget::new(&redactions);
        let lead = "a".repeat(MAX_DOC_ITEM_BYTES - 8);

        let kept = docs.admit_text(format!("{lead}{secret}{lead}")).unwrap();

        assert!(!kept.contains("s3cr"), "the secret was not masked");
        assert!(docs.truncated);
        assert!(MAX_DOC_BYTES_PER_CALL - docs.remaining <= MAX_DOC_ITEM_BYTES);
    }

    #[test]
    fn test_detail_is_omitted_once_the_call_budget_is_spent() {
        let redactions = Redactions::default();
        let mut docs = DocBudget::new(&redactions);
        let kept: Vec<_> = (0..100)
            .map(|_| docs.admit_text("d".repeat(MAX_DOC_ITEM_BYTES)))
            .collect();
        assert!(kept.iter().any(Option::is_none));
        assert!(docs.truncated);
    }

    #[test]
    fn test_insert_text_is_never_cut_or_masked() {
        let secret = "s3cr3t-value-0123456789";
        let redactions = Redactions::new([("API_TOKEN".to_owned(), secret.to_owned())]);
        let mut docs = DocBudget::new(&redactions);

        assert_eq!(
            docs.admit_whole("print()".to_owned()).as_deref(),
            Some("print()")
        );
        assert_eq!(docs.admit_whole(format!("f({secret})")), None);
        assert!(!docs.truncated);
        assert_eq!(docs.admit_whole("a".repeat(MAX_DOC_ITEM_BYTES + 1)), None);
        assert!(docs.truncated);
    }

    #[test]
    #[expect(
        clippy::literal_string_with_formatting_args,
        reason = "LSP snippet placeholder, not a format argument"
    )]
    fn test_insert_text_prefers_the_text_edit_and_omits_label_copies_and_snippets() {
        let mut with_edit = item("f");
        with_edit.text_edit = Some(lsp_types::CompletionItemTextEdit::TextEdit(edit("foo(x)")));
        with_edit.insert_text = Some("ignored".to_owned());
        assert_eq!(insert_text_of(&mut with_edit).as_deref(), Some("foo(x)"));

        let mut plain = item("foo");
        plain.insert_text = Some("foo".to_owned());
        assert_eq!(insert_text_of(&mut plain), None);

        let mut bare = item("foo");
        assert_eq!(insert_text_of(&mut bare), None);

        let mut snippet = item("foo");
        snippet.insert_text = Some("foo(${1:x})".to_owned());
        snippet.insert_text_format = Some(lsp_types::InsertTextFormat::Snippet);
        assert_eq!(insert_text_of(&mut snippet), None);
    }

    #[test]
    fn test_merge_resolved_keeps_eager_edits_and_takes_the_rest() {
        let mut eager = item("a");
        eager.additional_text_edits = Some(vec![edit("use a;")]);
        let mut resolved = item("a");
        resolved.additional_text_edits = Some(vec![edit("use b;")]);
        resolved.detail = Some("fn a()".to_owned());
        merge_resolved(&mut eager, resolved);
        assert_eq!(eager.additional_text_edits.unwrap()[0].new_text, "use a;");
        assert_eq!(eager.detail.as_deref(), Some("fn a()"));

        let mut bare = item("b");
        let mut resolved = item("b");
        resolved.additional_text_edits = Some(vec![edit("use b;")]);
        merge_resolved(&mut bare, resolved);
        assert!(has_additional_edits(&bare));
    }

    fn edit_json(text: &str) -> serde_json::Value {
        serde_json::json!({
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}},
            "newText": text,
        })
    }

    /// Serves one completion answer and then `resolves` resolve requests,
    /// each answered by `answer` (`None` is an error response).
    async fn complete(
        resolve_provider: bool,
        items: serde_json::Value,
        resolves: usize,
        answer: impl Fn(&serde_json::Value) -> Option<serde_json::Value>,
    ) -> serde_json::Value {
        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities {
            completion_provider: Some(lsp_types::CompletionOptions {
                resolve_provider: Some(resolve_provider),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (translator, mut server) = translator_with_capabilities_and_encoding(
            &dir,
            &server_id,
            caps,
            lsp_types::PositionEncodingKind::UTF8,
        );
        let path = dir.path().join("main.rs");
        fs::write(&path, "doc.getEl").unwrap();
        let handle = {
            let translator = Arc::clone(&translator);
            let path = path.to_string_lossy().to_string();
            tokio::spawn(async move {
                translator
                    .handle_completions(client_path(path), pos(1, 10), None)
                    .await
                    .map(|result| serde_json::to_value(result).unwrap())
            })
        };

        let mut wire = BufReader::new(&mut server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let request = read_framed_message(&mut wire).await;
        assert_eq!(request["method"], "textDocument/completion");
        write_response(&mut server.read_half_stdin, &request["id"], items).await;
        let mut requests = Vec::new();
        for _ in 0..resolves {
            let request = read_framed_message(&mut wire).await;
            assert_eq!(request["method"], "completionItem/resolve");
            requests.push(request);
        }
        for request in &requests {
            let id = &request["id"];
            match answer(&request["params"]) {
                Some(result) => write_response(&mut server.read_half_stdin, id, result).await,
                None => write_error_response(&mut server.read_half_stdin, id, -32603, "no").await,
            }
        }
        handle.await.unwrap().unwrap()
    }

    fn undocumented(count: usize) -> serde_json::Value {
        (0..count)
            .map(|index| serde_json::json!({"label": format!("f{index}"), "data": index}))
            .collect()
    }

    #[tokio::test]
    async fn test_completions_resolve_the_top_five_and_report_the_rest_unresolved() {
        let wire = complete(true, undocumented(7), MAX_COMPLETION_RESOLVES, |item| {
            let label = item["label"].as_str().unwrap();
            Some(serde_json::json!({
                "label": label,
                "detail": format!("detail {label}"),
                "documentation": format!("doc {label}"),
                "additionalTextEdits": [edit_json("use x;")],
            }))
        })
        .await;

        let items = wire["items"].as_array().unwrap();
        assert_eq!(items[0]["detail"], "detail f0");
        assert_eq!(items[4]["documentation"], "doc f4");
        assert_eq!(items[0]["additional_edits"], true);
        assert!(items[5].get("additional_edits").is_none());
        assert_eq!(wire["unresolved_items"], serde_json::json!([5, 6]));
    }

    #[tokio::test]
    async fn test_a_failed_resolve_leaves_the_item_unresolved() {
        let wire = complete(true, undocumented(2), 2, |item| {
            (item["label"] == "f1").then(|| serde_json::json!({"label": "f1", "detail": "ok"}))
        })
        .await;

        assert_eq!(wire["items"][1]["detail"], "ok");
        assert_eq!(wire["unresolved_items"], serde_json::json!([0]));
    }

    #[tokio::test]
    async fn test_documented_items_are_not_resolved_and_not_reported() {
        let items = serde_json::json!([{"label": "f", "documentation": "d"}]);
        let wire = complete(true, items, 0, |_| None).await;

        assert!(wire.get("unresolved_items").is_none());
        assert_eq!(wire["items"][0]["documentation"], "d");
    }

    #[tokio::test]
    async fn test_without_resolve_provider_nothing_is_resolved_or_reported() {
        let wire = complete(false, undocumented(3), 0, |_| None).await;

        assert!(wire.get("unresolved_items").is_none());
        assert!(wire["items"][0]["detail"].is_null());
    }

    #[tokio::test]
    async fn test_replace_range_is_reported_when_the_edit_inserts_the_label() {
        let range = serde_json::json!({
            "start": {"line": 0, "character": 4},
            "end": {"line": 0, "character": 9},
        });
        let items = serde_json::json!([
            {"label": "getElementById", "textEdit": {"range": range, "newText": "getElementById"}},
            {
                "label": "getElements",
                "insertTextFormat": 2,
                "textEdit": {"range": range, "newText": "getElements"},
            },
        ]);
        let wire = complete(false, items, 0, |_| None).await;
        let item = |label: &str| {
            wire["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["label"] == label)
                .unwrap()
                .clone()
        };

        assert!(item("getElementById").get("insert_text").is_none());
        assert_eq!(
            item("getElementById")["replace_range"]["start"]["character"],
            5
        );
        assert!(item("getElements").get("replace_range").is_none());
    }

    #[tokio::test]
    async fn test_eager_text_edits_and_insert_text_are_reported() {
        let items = serde_json::json!([{
            "label": " f(int x)",
            "insertText": "f",
            "additionalTextEdits": [edit_json("#include <x>\n")],
            "documentation": "d",
        }]);
        let wire = complete(true, items, 0, |_| None).await;

        assert_eq!(wire["items"][0]["insert_text"], "f");
        assert_eq!(wire["items"][0]["additional_edits"], true);
    }
}
