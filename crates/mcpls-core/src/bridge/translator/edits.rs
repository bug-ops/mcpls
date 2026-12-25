//! Rename, prepare-rename, file-rename, format-document, format-range, and code-actions handlers.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Component, Path, PathBuf};

use globset::GlobBuilder;
use lsp_types::{FormattingOptions, WorkDoneProgressParams};
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::Translator;
use super::diagnostics::diagnostic_to_mcp;
use super::dto::{
    BoundedRange, CodeAction, CodeActionsResult, CommandDescription, DocumentChanges, DroppedEdits,
    FileOperation, FormatDocumentResult, NewName, Position, PrepareRenameOutcome,
    PrepareRenameResult, RenameResult, TextEdit, WorkspaceChange, WorkspaceEditDescription,
};
use super::encoding_ctx::EncodingCtx;
use super::indentation::{INFERENCE_MAX_LINES, IndentationRequest, infer_indentation};
use super::kind_filter::CodeActionKindFilter;
use super::navigation::ItemBudget;
use super::positioned::{
    Positioned, RequestTimeout, Settled, SettledRequest, Unsettled, budgeted, document_request,
    edit_is_empty,
};
use super::routing::{Capability, FileLocalCapability, IndexingGate, PreparedDocument};
use crate::bridge::{ClientPath, EditUriVerdict, LspLine, WorkspaceRoots, path_to_uri};
use crate::config::ServerId;
use crate::error::{Error, ErrorChain, Result, is_invalid_offset};
use crate::escape_control;
use crate::lsp::{JsonRpcError, LspClient, UnclassifiedError};
use crate::redaction::Redactions;
use crate::util::lock_std;

impl RequestTimeout for lsp_types::RenameFilesParams {}

impl SettledRequest for lsp_types::WillRenameFilesRequest {
    const UNSETTLED: Unsettled = Unsettled::Fail;

    // The params carry no token, so the server's own progress for this request
    // reads as a load: at worst one re-ask or a retryable error.
    fn work_done(_: &mut Self::Params) -> Option<&mut WorkDoneProgressParams> {
        None
    }

    fn is_empty(result: &Self::Result) -> bool {
        edit_is_empty(result.as_ref())
    }
}

/// Longest `willRename` filter glob compiled; a longer one matches nothing.
const MAX_FILTER_GLOB_BYTES: usize = 4096;

/// Most `willRename` filters of one server that are matched; the rest match
/// nothing.
const MAX_WILL_RENAME_FILTERS: usize = 32;

/// The `willRename` filters the server registered, copied out so their globs
/// compile without the server registry locked.
fn will_rename_filters(
    capabilities: &lsp_types::ServerCapabilities,
) -> Vec<lsp_types::FileOperationFilter> {
    capabilities
        .workspace
        .as_ref()
        .and_then(|workspace| workspace.file_operations.as_ref())
        .and_then(|operations| operations.will_rename.as_ref())
        .map_or_default(|registration| {
            registration
                .filters
                .iter()
                .take(MAX_WILL_RENAME_FILTERS)
                .cloned()
                .collect()
        })
}

/// Whether one of the `filters` covers the file at `path`.
fn will_rename_covers(filters: &[lsp_types::FileOperationFilter], path: &Path) -> bool {
    let path = path.to_string_lossy();
    let path = if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.into_owned()
    };
    filters.iter().any(|filter| filter_covers(filter, &path))
}

fn filter_covers(filter: &lsp_types::FileOperationFilter, path: &str) -> bool {
    let pattern = &filter.pattern;
    if filter
        .scheme
        .as_deref()
        .is_some_and(|scheme| scheme != "file")
        || pattern
            .matches
            .as_ref()
            .is_some_and(|kind| *kind != lsp_types::FileOperationPatternKind::File)
        || pattern.glob.len() > MAX_FILTER_GLOB_BYTES
    {
        return false;
    }
    let ignore_case = pattern
        .options
        .as_ref()
        .and_then(|options| options.ignore_case)
        .unwrap_or(false);
    GlobBuilder::new(&pattern.glob)
        .literal_separator(true)
        .case_insensitive(ignore_case)
        .build()
        .is_ok_and(|glob| glob.compile_matcher().is_match(path))
}

/// Convert a raw LSP `WorkspaceEdit` into ordered MCP [`WorkspaceChange`]s.
///
/// A non-empty `documentChanges` wins over the `changes` map, as LSP 3.17
/// asks of a client that declares `workspace.workspaceEdit.documentChanges`;
/// its entries keep the server's order, which file operations depend on. The
/// choice is made once, from the raw fields, before any per-entry filtering
/// (#475 M1). A `changes` entry whose URI `documentChanges` does not name
/// counts as `shadowed` (#498).
///
/// Every URI is checked against `workspace_roots`
/// ([`WorkspaceRoots::edit_uri_verdict`]): a text edit or file operation
/// outside is dropped, as is a text edit or operation on a protected path (a
/// root, an ancestor of one, or `.git`). Edits beyond
/// `MAX_NORMALIZED_LOCATIONS` are counted in `exceeds_item_cap` (#487): each
/// file's edit list is admitted whole or not at all, a file operation costs
/// one, all from the caller's `budget`, which the caller shares across every
/// edit of one response. `edit_kind` names the caller for the dropped-entry
/// log line (e.g. `"rename edit"`, `"code-action edit"`).
async fn convert_workspace_edit(
    edit: lsp_types::WorkspaceEdit,
    ctx: &EncodingCtx,
    workspace_roots: &WorkspaceRoots,
    edit_kind: &str,
    budget: &mut ItemBudget,
) -> (Vec<WorkspaceChange>, DroppedEdits) {
    let mut converter = WorkspaceEditConverter {
        ctx,
        workspace_roots,
        edit_kind,
        budget,
        dropped: DroppedEdits::default(),
        changes: Vec::new(),
    };

    if let Some(document_changes) = edit.document_changes.filter(|c| !c.is_empty()) {
        if let Some(changes_map) = edit.changes {
            converter.tally_shadowed(changes_map.keys(), &document_changes);
        }
        converter.convert_document_changes(document_changes).await;
    } else if let Some(changes_map) = edit.changes {
        converter.convert_changes_map(changes_map).await;
    }

    (converter.changes, converter.dropped)
}

/// Mutable state threaded through [`convert_workspace_edit`]'s two source
/// branches so they share one item budget and one drop tally.
struct WorkspaceEditConverter<'a> {
    ctx: &'a EncodingCtx,
    workspace_roots: &'a WorkspaceRoots,
    edit_kind: &'a str,
    budget: &'a mut ItemBudget,
    dropped: DroppedEdits,
    changes: Vec<WorkspaceChange>,
}

impl WorkspaceEditConverter<'_> {
    /// Whether `uri` may be written through (see
    /// [`WorkspaceRoots::edit_uri_verdict`]: exact-case lexical containment
    /// plus canonical containment) and is not a protected path
    /// ([`WorkspaceRoots::protects`]); a refused URI is logged and tallied in
    /// `dropped.out_of_workspace`, or in `dropped.invalid_path` when its path
    /// carries a name the filesystem rejects, as a side effect.
    async fn check_in_workspace(&mut self, uri: &lsp_types::Uri) -> bool {
        match self.workspace_roots.edit_uri_verdict(uri).await {
            EditUriVerdict::Admitted if self.workspace_roots.protects(uri).await => {
                tracing::warn!(
                    uri = uri.as_ref(),
                    edit_kind = %self.edit_kind,
                    "dropping edit on a protected path"
                );
                self.dropped.out_of_workspace = self.dropped.out_of_workspace.saturating_add(1);
                false
            }
            EditUriVerdict::Admitted => true,
            EditUriVerdict::OutOfWorkspace => {
                tracing::warn!(
                    uri = uri.as_ref(),
                    edit_kind = %self.edit_kind,
                    "dropping out-of-workspace edit"
                );
                self.dropped.out_of_workspace = self.dropped.out_of_workspace.saturating_add(1);
                false
            }
            EditUriVerdict::InvalidPath => {
                tracing::warn!(
                    edit_kind = %self.edit_kind,
                    "dropping edit whose path the filesystem rejects"
                );
                self.dropped.invalid_path = self.dropped.invalid_path.saturating_add(1);
                false
            }
        }
    }

    /// Admits one file's whole edit list against the budget, or tallies all
    /// of it as over the cap and returns `None`. Snippet edits are admitted
    /// (and so spend budget) before they are dropped as unsupported.
    fn admit_edits<T>(&mut self, edits: Vec<T>) -> Option<Vec<T>> {
        let total = edits.len();
        let admitted = self.budget.admit_whole(edits);
        if admitted.is_none() {
            self.dropped.exceeds_item_cap = self.dropped.exceeds_item_cap.saturating_add(total);
        }
        admitted
    }

    /// An entry whose edits were all dropped is left out; one that arrived
    /// empty still round-trips.
    fn push_entry(&mut self, uri: lsp_types::Uri, edits: Vec<TextEdit>, entry_dropped: usize) {
        if edits.is_empty() && entry_dropped > 0 {
            return;
        }
        self.changes
            .push(WorkspaceChange::Edit(DocumentChanges { uri, edits }));
    }

    async fn convert_changes_map(
        &mut self,
        changes_map: HashMap<lsp_types::Uri, Vec<lsp_types::TextEdit>>,
    ) {
        let mut entries: Vec<_> = changes_map.into_iter().collect();
        entries.sort_by(|(a, _), (b, _)| AsRef::<str>::as_ref(a).cmp(AsRef::<str>::as_ref(b)));
        for (uri, edits) in entries {
            if !self.check_in_workspace(&uri).await {
                continue;
            }
            let Some(edits) = self.admit_edits(edits) else {
                continue;
            };
            let mut text_edits = Vec::with_capacity(edits.len());
            for e in edits {
                text_edits.push(TextEdit {
                    range: self.ctx.normalize_range(&uri, e.range).await,
                    new_text: e.new_text,
                });
            }
            self.push_entry(uri, text_edits, 0);
        }
    }

    async fn convert_document_changes(&mut self, document_changes: Vec<lsp_types::DocumentChange>) {
        for change in document_changes {
            let tde = match change {
                lsp_types::DocumentChange::TextDocumentEdit(e) => e,
                lsp_types::DocumentChange::CreateFile(create) => {
                    let options = create.options.unwrap_or_default();
                    self.push_file_operation(FileOperation::Create {
                        uri: create.uri,
                        overwrite: options.overwrite,
                        ignore_if_exists: options.ignore_if_exists,
                    })
                    .await;
                    continue;
                }
                lsp_types::DocumentChange::RenameFile(rename) => {
                    let options = rename.options.unwrap_or_default();
                    self.push_file_operation(FileOperation::Rename {
                        old_uri: rename.old_uri,
                        new_uri: rename.new_uri,
                        overwrite: options.overwrite,
                        ignore_if_exists: options.ignore_if_exists,
                    })
                    .await;
                    continue;
                }
                lsp_types::DocumentChange::DeleteFile(delete) => {
                    let options = delete.options.unwrap_or_default();
                    self.push_file_operation(FileOperation::Delete {
                        uri: delete.uri,
                        recursive: options.recursive,
                        ignore_if_not_exists: options.ignore_if_not_exists,
                    })
                    .await;
                    continue;
                }
            };
            let edit_uri = tde.text_document.text_document_identifier.uri;
            if !self.check_in_workspace(&edit_uri).await {
                continue;
            }
            let Some(edits) = self.admit_edits(tde.edits) else {
                continue;
            };
            let mut entry_dropped = 0usize;
            let mut text_edits = Vec::with_capacity(edits.len());
            for one_of in edits {
                let text_edit = match one_of {
                    lsp_types::Edit::TextEdit(te) => TextEdit {
                        range: self.ctx.normalize_range(&edit_uri, te.range).await,
                        new_text: te.new_text,
                    },
                    lsp_types::Edit::AnnotatedTextEdit(ate) => TextEdit {
                        range: self
                            .ctx
                            .normalize_range(&edit_uri, ate.text_edit.range)
                            .await,
                        new_text: ate.text_edit.new_text,
                    },
                    // Snippet edits are an LSP 3.18 addition mcpls does not
                    // advertise support for (`WorkspaceEditClientCapabilities`
                    // carries no `snippetEditSupport`). A server can still send
                    // one; its `new_text` would carry literal snippet
                    // placeholder syntax (e.g. `${1:name}`), which would be
                    // written into the user's file as-is if treated as plain
                    // text -- this is dropped instead.
                    lsp_types::Edit::SnippetTextEdit(_) => {
                        tracing::debug!("dropping unsupported snippet text edit");
                        self.dropped.unsupported_snippet_edit =
                            self.dropped.unsupported_snippet_edit.saturating_add(1);
                        entry_dropped = entry_dropped.saturating_add(1);
                        continue;
                    }
                };
                text_edits.push(text_edit);
            }
            self.push_entry(edit_uri, text_edits, entry_dropped);
        }
    }

    /// Keeps `operation` only if every URI it names may be written through
    /// ([`Self::check_in_workspace`]) and the budget has room.
    async fn push_file_operation(&mut self, operation: FileOperation) {
        let uris = match &operation {
            FileOperation::Create { uri, .. } | FileOperation::Delete { uri, .. } => vec![uri],
            FileOperation::Rename {
                old_uri, new_uri, ..
            } => vec![old_uri, new_uri],
        };
        for uri in uris {
            if !self.check_in_workspace(uri).await {
                return;
            }
        }
        if let Some(operations) = self.admit_edits(vec![operation]) {
            self.changes
                .extend(operations.into_iter().map(WorkspaceChange::File));
        }
    }

    fn tally_shadowed<'u>(
        &mut self,
        losing: impl Iterator<Item = &'u lsp_types::Uri>,
        winner: &[lsp_types::DocumentChange],
    ) {
        let named: HashSet<&lsp_types::Uri> = winner
            .iter()
            .flat_map(|change| match change {
                lsp_types::DocumentChange::TextDocumentEdit(tde) => {
                    [Some(&tde.text_document.text_document_identifier.uri), None]
                }
                lsp_types::DocumentChange::CreateFile(create) => [Some(&create.uri), None],
                lsp_types::DocumentChange::RenameFile(rename) => {
                    [Some(&rename.old_uri), Some(&rename.new_uri)]
                }
                lsp_types::DocumentChange::DeleteFile(delete) => [Some(&delete.uri), None],
            })
            .flatten()
            .collect();
        for uri in losing.filter(|uri| !named.contains(uri)) {
            tracing::warn!(
                uri = uri.as_ref(),
                edit_kind = %self.edit_kind,
                "ignoring changes entry shadowed by documentChanges"
            );
            self.dropped.shadowed = self.dropped.shadowed.saturating_add(1);
        }
    }
}

/// Upper bound on the number of `codeAction/resolve` round-trips attempted
/// for a single `handle_code_actions` call.
///
/// mcpls advertises both `data_support` and `resolve_support: ["edit"]`
/// (`lsp/lifecycle.rs`), so a server such as rust-analyzer may defer the
/// edit on every returned action -- realistically 5-20 for a single cursor
/// position. Resolves run concurrently (see `handle_code_actions`) and each
/// is capped by `LspClient::code_action_resolve_timeout`, but an unbounded
/// count would still let one tool call fan out an unbounded number of LSP
/// requests. Actions beyond this limit are returned without an edit, exactly
/// as they were before this round-trip existed (#432).
const MAX_CODE_ACTION_RESOLVES: usize = 20;

/// Resolve a code action's deferred `edit` via `codeAction/resolve`.
///
/// Per LSP 3.16, a server may return a `CodeAction` with `data: Some(_)` and
/// `edit: None` from `textDocument/codeAction`, expecting the client to
/// follow up with `codeAction/resolve` to obtain the actual edit (#432) --
/// mcpls advertises `resolve_support` for `edit` (`lsp/lifecycle.rs`) but
/// previously never issued that follow-up request, so such an action was
/// always reported to the MCP caller with no edit at all.
///
/// Returns the *original* `action` with only its `edit` field replaced by
/// the resolve response's `edit`, rather than the resolve response
/// wholesale: mcpls's `resolve_support` advertises exactly one resolvable
/// property (`edit`), so a server that builds a fresh `CodeAction` in its
/// resolve handler instead of mutating the one it was handed could otherwise
/// silently drop `kind`, `command`, `diagnostics`, `is_preferred`, or
/// `disabled`.
///
/// Falls back to the original, edit-less `action` on any resolve failure
/// (timeout, server error, or a server that does not actually implement
/// resolve despite advertising it) -- a missing edit is strictly better than
/// failing the whole `code_actions` call over one unresolvable action.
async fn resolve_code_action(
    client: &LspClient,
    server_id: &ServerId,
    mut action: lsp_types::CodeAction,
) -> lsp_types::CodeAction {
    let outcome = budgeted::<lsp_types::CodeActionResolveRequest>(client, action.clone()).await;
    match outcome {
        Ok(resolved) => {
            if resolved.edit.is_some() {
                action.edit = resolved.edit;
            } else {
                tracing::debug!(
                    %server_id,
                    title = %action.title,
                    "codeAction/resolve succeeded but returned no edit"
                );
            }
        }
        Err(err) => {
            tracing::warn!(
                %server_id,
                title = %action.title,
                error = %ErrorChain(&err),
                "codeAction/resolve failed, returning action without edit"
            );
        }
    }
    action
}

/// Resolves up to [`MAX_CODE_ACTION_RESOLVES`] deferred actions in `entries`
/// concurrently -- via [`resolve_code_action`] -- replacing each resolved
/// entry in place.
///
/// Runs the round-trips through a [`JoinSet`] rather than sequentially so
/// this call's added latency stays close to one resolve's, not proportional
/// to how many deferred actions the response contains (#432).
async fn resolve_deferred_code_actions(
    entries: &mut [lsp_types::CodeActionResponse],
    client: &LspClient,
    server_id: &ServerId,
) {
    let mut resolve_tasks = JoinSet::new();
    let mut skipped_due_to_cap = 0usize;
    for (index, entry) in entries.iter().enumerate() {
        let lsp_types::CodeActionResponse::CodeAction(action) = entry else {
            continue;
        };
        if action.edit.is_some() || action.data.is_none() {
            continue;
        }
        if resolve_tasks.len() >= MAX_CODE_ACTION_RESOLVES {
            skipped_due_to_cap = skipped_due_to_cap.saturating_add(1);
            continue;
        }
        let client = client.clone();
        let server_id = server_id.clone();
        let action = action.clone();
        resolve_tasks.spawn(async move {
            (
                index,
                resolve_code_action(&client, &server_id, action).await,
            )
        });
    }
    if skipped_due_to_cap > 0 {
        tracing::warn!(
            %server_id,
            skipped = skipped_due_to_cap,
            cap = MAX_CODE_ACTION_RESOLVES,
            "codeAction/resolve cap reached, returning some actions without edit"
        );
    }

    while let Some(result) = resolve_tasks.join_next().await {
        match result {
            Ok((index, resolved_action)) => {
                if let Some(slot) = entries.get_mut(index) {
                    *slot = lsp_types::CodeActionResponse::CodeAction(resolved_action);
                }
            }
            Err(join_err) => {
                // The original, edit-less action already in `entries` is
                // kept as-is -- same graceful-degradation outcome as a
                // resolve request that returns an LSP error.
                tracing::warn!(
                    %server_id,
                    error = %join_err,
                    "codeAction/resolve task panicked, returning action without edit"
                );
            }
        }
    }
}

/// Convert LSP code action to MCP code action. `uri` is the queried
/// document's own URI, used for the action's `diagnostics` (always scoped to
/// the requested document); `edit`'s per-file URIs (from either `changes` or
/// `documentChanges`) are each checked against `workspace_roots` before being
/// trusted -- see [`WorkspaceRoots::edit_uri_verdict`].
async fn convert_code_action(
    action: lsp_types::CodeAction,
    ctx: &EncodingCtx,
    uri: &lsp_types::Uri,
    workspace_roots: &WorkspaceRoots,
    budget: &mut ItemBudget,
) -> CodeAction {
    let diagnostics = match action.diagnostics {
        Some(diags) => {
            let diags = budget.admit(diags);
            let mut result = Vec::with_capacity(diags.len());
            for d in &diags {
                result.push(diagnostic_to_mcp(d, ctx, uri).await);
            }
            result
        }
        None => Vec::new(),
    };

    let edit = match action.edit {
        Some(edit) => {
            let (changes, dropped) =
                convert_workspace_edit(edit, ctx, workspace_roots, "code-action edit", budget)
                    .await;
            Some(WorkspaceEditDescription { changes, dropped })
        }
        None => None,
    };

    let command = action.command.map(|cmd| {
        let arguments = cmd.arguments.unwrap_or_default();
        CommandDescription {
            title: cmd.title,
            command: cmd.command,
            arguments,
        }
    });

    CodeAction {
        title: action.title,
        kind: action.kind.map(String::from),
        diagnostics,
        edit,
        command,
        is_preferred: action.is_preferred.unwrap_or(false),
    }
}

/// Most diagnostics one code action request carries.
const MAX_CONTEXT_DIAGNOSTICS: usize = 64;

/// Whether two ranges share a position; ranges that only touch count, so a
/// cursor at either end of a diagnostic selects it.
fn overlaps(a: lsp_types::Range, b: lsp_types::Range) -> bool {
    let key = |position: lsp_types::Position| (position.line, position.character);
    key(a.start) <= key(b.end) && key(b.start) <= key(a.end)
}

/// Convert LSP formatting edits into MCP edits in 1-based coordinates.
async fn convert_text_edits(
    edits: Vec<lsp_types::TextEdit>,
    ctx: &EncodingCtx,
    uri: &lsp_types::Uri,
) -> Vec<TextEdit> {
    let mut converted = Vec::with_capacity(edits.len());
    for edit in edits {
        converted.push(TextEdit {
            range: ctx.normalize_range(uri, edit.range).await,
            new_text: edit.new_text,
        });
    }
    converted
}

/// The code of a `textDocument/prepareRename` failure that means "no renameable
/// symbol here": `InvalidParams` (rust-analyzer), the catch-all
/// `UnknownErrorCode` (clangd), or `InternalError` saying "cannot rename"
/// (typescript-language-server).
fn not_renameable_code(response: &JsonRpcError) -> Option<lsp_types::ErrorCodes> {
    let code = lsp_types::ErrorCodes::from(response.code);
    let rejected = match code {
        lsp_types::ErrorCodes::InvalidParams | lsp_types::ErrorCodes::UnknownErrorCode => true,
        lsp_types::ErrorCodes::InternalError => response
            .message
            .to_ascii_lowercase()
            .contains("cannot rename"),
        _ => false,
    };
    rejected.then_some(code)
}

/// Classify a failed `prepareRename` request.
///
/// rust-analyzer reports an out-of-range position as `-32602` with its
/// "Invalid offset" text, so `mcp_error_kind` is consulted first: a
/// caller-fault position stays an error and is never read as "not renameable".
fn prepare_rename_rejection(
    err: UnclassifiedError,
    redactions: &Redactions,
) -> Result<PrepareRenameOutcome> {
    let rejection = err.server_error().and_then(|response| {
        let code = not_renameable_code(response)?;
        (!is_invalid_offset(response))
            .then(|| (escape_control(&response.message).into_owned(), code))
    });
    let Some((message, code)) = rejection else {
        return Err(err.surface());
    };
    drop(err.handled());
    if code == lsp_types::ErrorCodes::UnknownErrorCode {
        tracing::warn!(
            error = %crate::util::truncate_str(
                &redactions.apply(&message),
                crate::util::MAX_LOG_STRING_BYTES
            ),
            "prepareRename failed with the catch-all UnknownErrorCode; reported as not_renameable"
        );
    }
    Ok(PrepareRenameOutcome::NotRenameable {
        server_message: Some(message),
    })
}

impl Translator {
    /// Handle rename request.
    ///
    /// # Errors
    ///
    /// Returns an error if the LSP request fails, the file cannot be opened, the routed server
    /// does not advertise `renameProvider` support, or the server is still
    /// indexing the workspace (see `Translator::wait_for_indexing_ready`) --
    /// a rename needs the same whole-workspace reference index as
    /// `get_references`. Returns [`Error::DocumentsOutOfSync`] when the server
    /// may still hold old content of an open file.
    pub async fn handle_rename(
        &self,
        file_path: ClientPath,
        position: Position,
        new_name: NewName,
    ) -> Result<RenameResult> {
        // `Unsettled::Fail` turns an unsettled rename into an error, so the
        // settlement carries nothing here.
        let Positioned {
            result:
                Settled {
                    result: response,
                    settlement: _,
                },
            ctx,
            doc: _doc,
        } = self
            .position_request_settled::<lsp_types::RenameRequest>(
                &file_path,
                position,
                IndexingGate::Required(Capability::Rename),
                new_name.into_string(),
            )
            .await?;

        Ok(self.rename_result(response, &ctx, "rename edit").await)
    }

    /// The result of a rename whose server answered `response`.
    async fn rename_result(
        &self,
        response: Option<lsp_types::WorkspaceEdit>,
        ctx: &EncodingCtx,
        edit_kind: &str,
    ) -> RenameResult {
        let (changes, dropped) = if let Some(edit) = response {
            convert_workspace_edit(
                edit,
                ctx,
                &self.workspace_roots,
                edit_kind,
                &mut ItemBudget::new(),
            )
            .await
        } else {
            (vec![], DroppedEdits::default())
        };

        RenameResult {
            changes,
            dropped,
            positions_degraded: ctx.positions_degraded(),
        }
    }

    /// Handle a request for the edits the server wants applied when the file
    /// at `old_path` is renamed to `new_path`. Nothing is written or renamed.
    ///
    /// # Errors
    ///
    /// Returns an error if `old_path` is not an openable file inside the
    /// workspace, `new_path` is outside it, protected or a directory, the
    /// routed server does not support `workspace/willRenameFiles` or
    /// registered no filter covering `old_path`, no settled answer can be had
    /// while the server loads, the server may still hold old content of an
    /// open file ([`Error::DocumentsOutOfSync`]), or the request fails.
    pub(crate) async fn handle_file_rename_edits(
        &self,
        old_path: ClientPath,
        new_path: ClientPath,
    ) -> Result<RenameResult> {
        let started = Instant::now();
        let doc = self
            .prepare_gated_document(
                &old_path,
                IndexingGate::Required(Capability::WillRenameFiles),
            )
            .await?;
        let filters = lock_std(&self.servers)
            .server(doc.server_id())
            .map(|server| will_rename_filters(server.capabilities()));
        if !filters.is_none_or(|filters| will_rename_covers(&filters, doc.path())) {
            return Err(Error::RenameNotCovered {
                server_id: doc.server_id().clone(),
                path: doc.path().to_path_buf(),
            });
        }
        let new_uri = self.rename_target_uri(&new_path).await?;
        let params = lsp_types::RenameFilesParams::new(vec![lsp_types::FileRename::new(
            doc.uri().clone(),
            new_uri,
        )]);
        // `Unsettled::Fail`: an edit from a loading server would miss files.
        let response = self
            .settled_request::<lsp_types::WillRenameFilesRequest>(&doc, params, started)
            .await?
            .result;

        let ctx = self.encoding_ctx(doc.server_id());
        Ok(self.rename_result(response, &ctx, "file rename edit").await)
    }

    /// The URI of `new_path`, which need not exist: inside the roots, not
    /// protected, its directory canonical as the old path's is, and its file
    /// name as the client wrote it.
    async fn rename_target_uri(&self, new_path: &ClientPath) -> Result<lsp_types::Uri> {
        let written = new_path.as_path();
        let malformed = |source| Error::MalformedPath {
            path: written.to_path_buf(),
            source,
        };
        let outside = || Error::PathOutsideWorkspace(written.to_path_buf());
        let absolute = std::path::absolute(written).map_err(malformed)?;
        if absolute
            .components()
            .any(|component| component == Component::ParentDir)
        {
            return Err(malformed(io::Error::new(
                io::ErrorKind::InvalidInput,
                "`..` is not allowed in a new path",
            )));
        }
        // Canonicalizing the file name would turn a case-only rename, or a
        // rename over a symlink, into another name.
        let (Some(directory), Some(name)) = (absolute.parent(), absolute.file_name()) else {
            return Err(outside());
        };
        let target = self
            .canonical_directory(directory)
            .await?
            .ok_or_else(outside)?
            .join(name);
        match tokio::fs::metadata(&target).await {
            Ok(metadata) if !metadata.is_file() => return Err(Error::NotARegularFile(target)),
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => {
                return Err(malformed(error));
            }
            _ => {}
        }
        let uri = path_to_uri(&target)?;
        match self.workspace_roots.edit_uri_verdict(&uri).await {
            EditUriVerdict::Admitted => {}
            EditUriVerdict::OutOfWorkspace => return Err(outside()),
            EditUriVerdict::InvalidPath => {
                return Err(malformed(io::ErrorKind::InvalidFilename.into()));
            }
        }
        if self.workspace_roots.protects(&uri).await {
            return Err(outside());
        }
        Ok(uri)
    }

    /// The absolute `directory` with its deepest existing ancestor
    /// canonicalized and validated, or `None` when no ancestor exists.
    async fn canonical_directory(&self, directory: &Path) -> Result<Option<PathBuf>> {
        for ancestor in directory.ancestors() {
            let ancestor_path = ClientPath::try_from(ancestor.to_path_buf())?;
            match self.validate_path(&ancestor_path).await {
                Ok(canonical) => {
                    let missing = directory.trim_prefix(ancestor);
                    let canonical = canonical.into_path_buf();
                    // Joining an empty path would append a separator.
                    return Ok(Some(if missing.is_empty() {
                        canonical
                    } else {
                        canonical.join(missing)
                    }));
                }
                Err(Error::FileIo { source, .. }) if source.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    /// Handle a prepare rename request: whether the symbol at `position` can
    /// be renamed, and the range a rename would replace.
    ///
    /// Routes with `rename_symbol` (the `Rename` route), so
    /// the verdict comes from the server that would perform the rename. A
    /// `null` answer, or `defaultBehavior: false`, carries no range and no
    /// permission to rename, so both read as not renameable.
    ///
    /// # Errors
    ///
    /// Returns an error if the position is invalid or its line lies beyond
    /// the end of the document ([`crate::Error::PositionBeyondDocument`]), the LSP
    /// request fails for a reason other than rejecting the position, the
    /// file cannot be opened, the routed server does not advertise rename
    /// preparation support (`renameProvider.prepareProvider`), or the server
    /// is still indexing the workspace.
    pub async fn handle_prepare_rename(
        &self,
        file_path: ClientPath,
        position: Position,
    ) -> Result<PrepareRenameResult> {
        let Positioned {
            result: response,
            ctx,
            doc,
        } = self
            .position_call::<lsp_types::PrepareRenameRequest>(
                &file_path,
                position,
                IndexingGate::Required(Capability::PrepareRename),
                (),
            )
            .await?
            .send_classified()
            .await;
        let response_uri = doc.uri();
        let outcome = match response {
            Ok(Some(lsp_types::PrepareRenameResult::Range(range))) => {
                PrepareRenameOutcome::Renameable {
                    range: ctx.normalize_range(response_uri, range).await,
                    placeholder: None,
                }
            }
            Ok(Some(lsp_types::PrepareRenameResult::PrepareRenamePlaceholder(p))) => {
                PrepareRenameOutcome::Renameable {
                    range: ctx.normalize_range(response_uri, p.range).await,
                    placeholder: Some(p.placeholder),
                }
            }
            Ok(Some(lsp_types::PrepareRenameResult::PrepareRenameDefaultBehavior(d)))
                if d.default_behavior =>
            {
                PrepareRenameOutcome::DefaultBehavior
            }
            Ok(Some(lsp_types::PrepareRenameResult::PrepareRenameDefaultBehavior(_)) | None) => {
                PrepareRenameOutcome::NotRenameable {
                    server_message: None,
                }
            }
            Err(err) => prepare_rename_rejection(err, &self.server_text_redactions())?,
        };

        Ok(PrepareRenameResult {
            outcome,
            positions_degraded: ctx.positions_degraded(),
        })
    }

    /// The pushed diagnostics of `doc` overlapping `range`, as the server
    /// published them, for `CodeActionContext`: TypeScript and clangd build
    /// their quick fixes from these.
    ///
    /// Only the routed server's own publish for the synced version (or an
    /// unversioned one) is sent, since a stale or foreign diagnostic, or one
    /// without its `data`, can suppress results. The cache bounds and redacts
    /// messages, so a fix keyed on an affected message may not be offered.
    async fn context_diagnostics(
        &self,
        doc: &PreparedDocument,
        range: lsp_types::Range,
    ) -> Vec<lsp_types::Diagnostic> {
        let Some(cache) = &self.notification_cache else {
            return Vec::new();
        };
        let synced = self
            .document_tracker
            .synced_version(doc.path(), doc.server_id());
        let published = cache
            .lock()
            .await
            .pushed_diagnostics_of(doc.uri(), doc.server_id());
        let mut context: Vec<lsp_types::Diagnostic> = Vec::new();
        // One server may publish the same list under two spellings.
        for diagnostic in published
            .into_iter()
            .filter(|info| info.version.is_none() || info.version == synced)
            .flat_map(|info| info.diagnostics)
            .filter(|diagnostic| overlaps(diagnostic.range, range))
        {
            if context.len() == MAX_CONTEXT_DIAGNOSTICS {
                break;
            }
            if !context.contains(&diagnostic) {
                context.push(diagnostic);
            }
        }
        context
    }

    /// The formatting options for `path`: the caller's, with each omitted one
    /// inferred from the file's text.
    fn formatting_options(&self, path: &Path, request: IndentationRequest) -> FormattingOptions {
        let inferred = request
            .is_partial()
            .then(|| {
                self.document_tracker
                    .line_window(path, LspLine::new(0), INFERENCE_MAX_LINES)
            })
            .flatten()
            .and_then(|text| infer_indentation(&text));
        FormattingOptions::from(request.resolve(inferred.unwrap_or_default()))
    }

    /// Handle format document request.
    ///
    /// # Errors
    ///
    /// Returns an error if the LSP request fails, the file cannot be opened,
    /// or the routed server does not advertise `documentFormattingProvider` support.
    pub async fn handle_format_document(
        &self,
        file_path: ClientPath,
        indentation: IndentationRequest,
    ) -> Result<FormatDocumentResult> {
        let doc = self
            .prepare_gated_document(
                &file_path,
                IndexingGate::FileLocal(FileLocalCapability::FormatDocument),
            )
            .await?;
        let ctx = self.encoding_ctx(doc.server_id());
        let response_uri = doc.uri().clone();

        let options = self.formatting_options(doc.path(), indentation);
        let response =
            document_request::<lsp_types::DocumentFormattingRequest>(&doc, options).await?;

        Ok(FormatDocumentResult {
            edits: convert_text_edits(response.unwrap_or_default(), &ctx, &response_uri).await,
            positions_degraded: ctx.positions_degraded(),
        })
    }

    /// Handle format range request: formatting edits for only `start..end`.
    ///
    /// # Errors
    ///
    /// Returns an error if the range is invalid (zero or oversized
    /// positions, start after end), a line lies beyond the end of the
    /// document ([`crate::Error::PositionBeyondDocument`]), the LSP request fails,
    /// the file cannot be opened, or the routed server does not advertise
    /// `documentRangeFormattingProvider` support.
    pub async fn handle_format_range(
        &self,
        file_path: ClientPath,
        range: BoundedRange,
        indentation: IndentationRequest,
    ) -> Result<FormatDocumentResult> {
        let mut call = self
            .range_call::<lsp_types::DocumentRangeFormattingRequest>(
                &file_path,
                IndexingGate::FileLocal(FileLocalCapability::FormatRange),
                range.range(),
                FormattingOptions::default(),
            )
            .await?;
        call.params.options = self.formatting_options(call.doc.path(), indentation);
        let Positioned {
            result: response,
            ctx,
            doc,
        } = call.send().await?;
        let response_uri = doc.uri().clone();

        Ok(FormatDocumentResult {
            edits: convert_text_edits(response.unwrap_or_default(), &ctx, &response_uri).await,
            positions_degraded: ctx.positions_degraded(),
        })
    }

    /// Handle code actions request.
    ///
    /// For an action returned with `data` present but `edit` absent, and
    /// only when the routed server's `codeActionProvider` advertises
    /// `resolveProvider: true`, follows up with a `codeAction/resolve`
    /// request to populate the edit before returning the action (#432).
    ///
    /// # Errors
    ///
    /// Returns an error if the LSP request fails, the file cannot be opened,
    /// the routed server does not advertise `codeActionProvider` support, or
    /// the server is still indexing the workspace (see
    /// `wait_for_indexing_ready`). Returns [`Error::DocumentsOutOfSync`] when
    /// the server may still hold old content of an open file.
    pub async fn handle_code_actions(
        &self,
        file_path: ClientPath,
        range: BoundedRange,
        kind_filter: Option<CodeActionKindFilter>,
    ) -> Result<CodeActionsResult> {
        let only = kind_filter.map(|k| vec![lsp_types::CodeActionKind::from(k)]);

        let context = lsp_types::CodeActionContext {
            diagnostics: vec![],
            only,
            trigger_kind: Some(lsp_types::CodeActionTriggerKind::Invoked),
        };

        let mut call = self
            .range_call::<lsp_types::CodeActionRequest>(
                &file_path,
                IndexingGate::Required(Capability::CodeActions),
                range.range(),
                context,
            )
            .await?;
        call.params.context.diagnostics =
            self.context_diagnostics(&call.doc, call.params.range).await;
        let Positioned {
            result: response,
            ctx,
            doc,
        } = call.send().await?;
        let (server_id, client) = (doc.server_id(), doc.client());
        let response_uri = doc.uri().clone();
        let mut budget = ItemBudget::new();
        let mut entries = budget.admit(response.unwrap_or_default());
        if self.code_action_resolve_supported(server_id) {
            resolve_deferred_code_actions(&mut entries, client, server_id).await;
        }

        let mut actions = Vec::with_capacity(entries.len());
        for action_or_command in entries {
            let action = match action_or_command {
                lsp_types::CodeActionResponse::CodeAction(action) => {
                    convert_code_action(
                        action,
                        &ctx,
                        &response_uri,
                        &self.workspace_roots,
                        &mut budget,
                    )
                    .await
                }
                lsp_types::CodeActionResponse::Command(cmd) => {
                    let arguments = cmd.arguments.unwrap_or_default();
                    CodeAction {
                        title: cmd.title.clone(),
                        kind: None,
                        diagnostics: Vec::new(),
                        edit: None,
                        command: Some(CommandDescription {
                            title: cmd.title,
                            command: cmd.command,
                            arguments,
                        }),
                        is_preferred: false,
                    }
                }
            };
            actions.push(action);
        }

        Ok(CodeActionsResult {
            actions,
            truncated: budget.truncated(),
            positions_degraded: ctx.positions_degraded(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::{assert_matches, fs};

    use lsp_types::TextDocumentIdentifier;
    use tokio::sync::Mutex;

    use super::*;

    fn edit_at(changes: &[WorkspaceChange], index: usize) -> &DocumentChanges {
        match &changes[index] {
            WorkspaceChange::Edit(edit) => edit,
            WorkspaceChange::File(operation) => panic!("file operation: {operation:?}"),
        }
    }
    use crate::bridge::notifications::ReportedSeverity;
    use crate::bridge::translator::testing::*;
    use crate::bridge::{NotificationCache, WorkspaceRoots};
    use crate::error::Error;
    use crate::test_lsp::{client_path, read_framed_message, write_response};

    /// S2/S4 regression: a `documentChanges` entry mixing a plain `TextEdit`
    /// with an `Edit::SnippetTextEdit` (LSP 3.18, reachable even though mcpls
    /// advertises no `snippetEditSupport`) must drop the snippet edit rather
    /// than pass its literal placeholder syntax (`${1:...}`) through as
    /// ordinary replacement text -- `handle_rename` is the one tool that
    /// rewrites the user's files.
    #[tokio::test]
    #[expect(
        clippy::literal_string_with_formatting_args,
        reason = "LSP snippet placeholders, not format arguments"
    )]
    async fn test_handle_rename_drops_snippet_text_edit_and_keeps_plain_edits() {
        use std::sync::Arc;
        use std::time::Duration;

        use tempfile::TempDir;
        use tokio::io::BufReader;
        use tokio::time::timeout;
        use url::Url;

        use crate::config::ServerId;

        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities {
            rename_provider: Some(lsp_types::RenameProvider::Bool(true)),
            ..Default::default()
        };
        let (translator, mut server) = translator_with_capabilities(&dir, &server_id, caps);

        let file_path = canonical_dir(&dir).join("main.rs");
        fs::write(&file_path, "fn old_name() {}").unwrap();

        let handle = {
            let translator = Arc::clone(&translator);
            let path = file_path.to_str().unwrap().to_string();
            tokio::spawn(async move {
                translator
                    .handle_rename(
                        client_path(path),
                        Position::at(1, 4),
                        NewName::new("new_name").unwrap(),
                    )
                    .await
            })
        };

        let file_uri = Url::from_file_path(&file_path).unwrap().to_string();
        let mut wire = BufReader::new(&mut server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let request = read_framed_message(&mut wire).await;
        assert_eq!(request["method"], "textDocument/rename");

        write_response(
            &mut server.read_half_stdin,
            &request["id"],
            serde_json::json!({
                "documentChanges": [
                    {
                        "textDocument": { "uri": file_uri, "version": 1 },
                        "edits": [
                            {
                                "range": {
                                    "start": {"line": 0, "character": 3},
                                    "end": {"line": 0, "character": 11}
                                },
                                "newText": "new_name"
                            },
                            {
                                "range": {
                                    "start": {"line": 0, "character": 0},
                                    "end": {"line": 0, "character": 0}
                                },
                                "snippet": { "value": "${1:comment}\n", "kind": "snippet" }
                            }
                        ]
                    }
                ]
            }),
        )
        .await;

        let result = timeout(Duration::from_secs(2), handle)
            .await
            .expect("handler call should not hang")
            .unwrap()
            .unwrap();

        assert_eq!(result.changes.len(), 1);
        assert_eq!(
            edit_at(&result.changes, 0).edits.len(),
            1,
            "the snippet edit must be dropped, not converted to literal text"
        );
        assert_eq!(edit_at(&result.changes, 0).edits[0].new_text, "new_name");
        assert!(
            !edit_at(&result.changes, 0)
                .edits
                .iter()
                .any(|e| e.new_text.contains("${1:comment}")),
            "snippet placeholder syntax must never appear as literal replacement text"
        );
        assert_eq!(
            result.dropped.unsupported_snippet_edit, 1,
            "the dropped snippet edit must be tallied so callers can tell the rename is incomplete"
        );
        assert_eq!(result.dropped.out_of_workspace, 0);
    }

    /// #415: a `documentChanges` entry whose URI falls outside every
    /// configured workspace root must be dropped -- the routed LSP server is
    /// a trust boundary, and a compromised/misbehaving server could
    /// otherwise smuggle an out-of-workspace path into a `WorkspaceEdit`
    /// alongside legitimate in-workspace entries.
    #[tokio::test]
    async fn test_handle_rename_drops_out_of_workspace_workspace_edit_entries() {
        use std::sync::Arc;
        use std::time::Duration;

        use tempfile::TempDir;
        use tokio::io::BufReader;
        use tokio::time::timeout;
        use url::Url;

        use crate::config::ServerId;

        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities {
            rename_provider: Some(lsp_types::RenameProvider::Bool(true)),
            ..Default::default()
        };
        let (translator, mut server) = translator_with_capabilities(&dir, &server_id, caps);

        let file_path = canonical_dir(&dir).join("main.rs");
        fs::write(&file_path, "fn old_name() {}").unwrap();
        let inside_uri = Url::from_file_path(&file_path).unwrap().to_string();
        let outside_uri = "file:///outside/workspace/evil.rs";

        let handle = {
            let translator = Arc::clone(&translator);
            let path = file_path.to_str().unwrap().to_string();
            tokio::spawn(async move {
                translator
                    .handle_rename(
                        client_path(path),
                        Position::at(1, 4),
                        NewName::new("new_name").unwrap(),
                    )
                    .await
            })
        };

        let mut wire = BufReader::new(&mut server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let request = read_framed_message(&mut wire).await;
        assert_eq!(request["method"], "textDocument/rename");

        let mut changes_map = serde_json::Map::new();
        changes_map.insert(
            inside_uri.clone(),
            serde_json::json!([
                {
                    "range": {
                        "start": {"line": 0, "character": 3},
                        "end": {"line": 0, "character": 11}
                    },
                    "newText": "new_name"
                }
            ]),
        );
        changes_map.insert(
            outside_uri.to_string(),
            serde_json::json!([
                {
                    "range": {
                        "start": {"line": 0, "character": 0},
                        "end": {"line": 0, "character": 3}
                    },
                    "newText": "evil"
                }
            ]),
        );

        write_response(
            &mut server.read_half_stdin,
            &request["id"],
            serde_json::json!({ "changes": changes_map }),
        )
        .await;

        let result = timeout(Duration::from_secs(2), handle)
            .await
            .expect("handler call should not hang")
            .unwrap()
            .unwrap();

        assert_eq!(
            result.changes.len(),
            1,
            "the out-of-workspace entry must be dropped, not forwarded"
        );
        assert_eq!(edit_at(&result.changes, 0).uri.as_ref(), inside_uri);
        assert_eq!(
            result.dropped.out_of_workspace, 1,
            "the dropped out-of-workspace entry must be tallied so callers can tell the rename is incomplete"
        );
        assert_eq!(result.dropped.unsupported_snippet_edit, 0);
    }

    #[tokio::test]
    async fn test_handle_code_actions_valid_kind_quickfix() {
        use tempfile::TempDir;

        let translator = Translator::builder();
        let temp_dir = TempDir::new().unwrap();
        let translator = translator
            .with_workspace_roots(
                WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap(),
            )
            .build();
        let test_file = temp_dir.path().join("test.rs");
        fs::write(&test_file, "fn main() {}").unwrap();

        let result = translator
            .handle_code_actions(
                client_path(test_file.to_str().unwrap()),
                bounded(Position::at(1, 1), Position::at(1, 10)),
                Some(CodeActionKindFilter::QuickFix),
            )
            .await;
        // Will fail due to no LSP server, but validates kind is accepted
        assert!(result.is_err());
        assert!(!matches!(result, Err(Error::InvalidKindFilter(_))));
    }

    #[tokio::test]
    async fn test_handle_code_actions_valid_kind_refactor() {
        use tempfile::TempDir;

        let translator = Translator::builder();
        let temp_dir = TempDir::new().unwrap();
        let translator = translator
            .with_workspace_roots(
                WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap(),
            )
            .build();
        let test_file = temp_dir.path().join("test.rs");
        fs::write(&test_file, "fn main() {}").unwrap();

        let result = translator
            .handle_code_actions(
                client_path(test_file.to_str().unwrap()),
                bounded(Position::at(1, 1), Position::at(1, 10)),
                Some(CodeActionKindFilter::Refactor),
            )
            .await;
        assert!(result.is_err());
        assert!(!matches!(result, Err(Error::InvalidKindFilter(_))));
    }

    #[tokio::test]
    async fn test_handle_code_actions_valid_kind_refactor_extract() {
        use tempfile::TempDir;

        let translator = Translator::builder();
        let temp_dir = TempDir::new().unwrap();
        let translator = translator
            .with_workspace_roots(
                WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap(),
            )
            .build();
        let test_file = temp_dir.path().join("test.rs");
        fs::write(&test_file, "fn main() {}").unwrap();

        let result = translator
            .handle_code_actions(
                client_path(test_file.to_str().unwrap()),
                bounded(Position::at(1, 1), Position::at(1, 10)),
                Some(CodeActionKindFilter::RefactorExtract),
            )
            .await;
        assert!(result.is_err());
        assert!(!matches!(result, Err(Error::InvalidKindFilter(_))));
    }

    #[tokio::test]
    async fn test_handle_code_actions_valid_kind_source() {
        use tempfile::TempDir;

        let translator = Translator::builder();
        let temp_dir = TempDir::new().unwrap();
        let translator = translator
            .with_workspace_roots(
                WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap(),
            )
            .build();
        let test_file = temp_dir.path().join("test.rs");
        fs::write(&test_file, "fn main() {}").unwrap();

        let result = translator
            .handle_code_actions(
                client_path(test_file.to_str().unwrap()),
                bounded(Position::at(1, 1), Position::at(1, 10)),
                Some(CodeActionKindFilter::SourceOrganizeImports),
            )
            .await;
        assert!(result.is_err());
        assert!(!matches!(result, Err(Error::InvalidKindFilter(_))));
    }

    #[tokio::test]
    async fn test_handle_code_actions_empty_range() {
        use tempfile::TempDir;

        let translator = Translator::builder();
        let temp_dir = TempDir::new().unwrap();
        let translator = translator
            .with_workspace_roots(
                WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap(),
            )
            .build();
        let test_file = temp_dir.path().join("test.rs");
        fs::write(&test_file, "fn main() {}").unwrap();

        // Empty range (same position) should be valid
        let result = translator
            .handle_code_actions(
                client_path(test_file.to_str().unwrap()),
                bounded(Position::at(1, 5), Position::at(1, 5)),
                None,
            )
            .await;
        // Will fail due to no LSP server, but validates range is accepted
        assert!(result.is_err());
        assert!(!matches!(result, Err(Error::InvalidKindFilter(_))));
    }

    #[tokio::test]
    async fn test_convert_code_action_minimal() {
        let lsp_action = lsp_types::CodeAction {
            title: "Fix issue".to_string(),
            kind: None,
            diagnostics: None,
            edit: None,
            command: None,
            is_preferred: None,
            disabled: None,
            tags: None,
            data: None,
        };

        let result = convert_code_action(
            lsp_action,
            &test_ctx(),
            &test_uri(),
            &WorkspaceRoots::default(),
            &mut ItemBudget::new(),
        )
        .await;
        assert_eq!(result.title, "Fix issue");
        assert!(result.kind.is_none());
        assert_eq!(result.diagnostics.len(), 0);
        assert!(result.edit.is_none());
        assert!(result.command.is_none());
        assert!(!result.is_preferred);
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "one scenario covering every severity"
    )]
    async fn test_convert_code_action_with_diagnostics_all_severities() {
        let lsp_diagnostics = vec![
            lsp_types::Diagnostic {
                range: lsp_types::Range {
                    start: lsp_types::Position {
                        line: 0,
                        character: 0,
                    },
                    end: lsp_types::Position {
                        line: 0,
                        character: 5,
                    },
                },
                severity: Some(lsp_types::DiagnosticSeverity::Error),
                message: "Error message".to_string().into(),
                code: Some(lsp_types::Code::Int(1)),
                source: None,
                code_description: None,
                related_information: None,
                tags: None,
                data: None,
            },
            lsp_types::Diagnostic {
                range: lsp_types::Range {
                    start: lsp_types::Position {
                        line: 1,
                        character: 0,
                    },
                    end: lsp_types::Position {
                        line: 1,
                        character: 5,
                    },
                },
                severity: Some(lsp_types::DiagnosticSeverity::Warning),
                message: "Warning message".to_string().into(),
                code: Some(lsp_types::Code::String("W001".to_string())),
                source: None,
                code_description: None,
                related_information: None,
                tags: None,
                data: None,
            },
            lsp_types::Diagnostic {
                range: lsp_types::Range {
                    start: lsp_types::Position {
                        line: 2,
                        character: 0,
                    },
                    end: lsp_types::Position {
                        line: 2,
                        character: 5,
                    },
                },
                severity: Some(lsp_types::DiagnosticSeverity::Information),
                message: "Info message".to_string().into(),
                code: None,
                source: None,
                code_description: None,
                related_information: None,
                tags: None,
                data: None,
            },
            lsp_types::Diagnostic {
                range: lsp_types::Range {
                    start: lsp_types::Position {
                        line: 3,
                        character: 0,
                    },
                    end: lsp_types::Position {
                        line: 3,
                        character: 5,
                    },
                },
                severity: Some(lsp_types::DiagnosticSeverity::Hint),
                message: "Hint message".to_string().into(),
                code: None,
                source: None,
                code_description: None,
                related_information: None,
                tags: None,
                data: None,
            },
        ];

        let lsp_action = lsp_types::CodeAction {
            title: "Fix all issues".to_string(),
            kind: Some(lsp_types::CodeActionKind::QuickFix),
            diagnostics: Some(lsp_diagnostics),
            edit: None,
            command: None,
            is_preferred: None,
            disabled: None,
            tags: None,
            data: None,
        };

        let result = convert_code_action(
            lsp_action,
            &test_ctx(),
            &test_uri(),
            &WorkspaceRoots::default(),
            &mut ItemBudget::new(),
        )
        .await;
        assert_eq!(result.diagnostics.len(), 4);
        assert_matches!(result.diagnostics[0].severity, ReportedSeverity::Error);
        assert_matches!(result.diagnostics[1].severity, ReportedSeverity::Warning);
        assert_matches!(
            result.diagnostics[2].severity,
            ReportedSeverity::Information
        );
        assert_matches!(result.diagnostics[3].severity, ReportedSeverity::Hint);
        assert_eq!(result.diagnostics[0].code, Some("1".to_string()));
        assert_eq!(result.diagnostics[1].code, Some("W001".to_string()));
    }

    #[tokio::test]
    async fn test_convert_code_action_with_workspace_edit() {
        use std::collections::HashMap;

        use url::Url;

        let dir = tempfile::TempDir::new().unwrap();
        let file_path = dir.path().join("test.rs");
        fs::write(&file_path, "fn main() {}").unwrap();
        let uri_string = Url::from_file_path(&file_path).unwrap().to_string();
        let uri = lsp_types::Uri::from(uri_string.as_str());
        let mut changes_map = HashMap::new();
        changes_map.insert(
            uri,
            vec![lsp_types::TextEdit {
                range: lsp_types::Range {
                    start: lsp_types::Position {
                        line: 0,
                        character: 0,
                    },
                    end: lsp_types::Position {
                        line: 0,
                        character: 5,
                    },
                },
                new_text: "fixed".to_string(),
            }],
        );

        let lsp_action = lsp_types::CodeAction {
            title: "Apply fix".to_string(),
            kind: Some(lsp_types::CodeActionKind::QuickFix),
            diagnostics: None,
            edit: Some(lsp_types::WorkspaceEdit {
                changes: Some(changes_map),
                document_changes: None,
                change_annotations: None,
            }),
            command: None,
            is_preferred: Some(true),
            disabled: None,
            tags: None,
            data: None,
        };

        let workspace_roots = WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap();
        let result = convert_code_action(
            lsp_action,
            &test_ctx(),
            &test_uri(),
            &workspace_roots,
            &mut ItemBudget::new(),
        )
        .await;
        assert!(result.edit.is_some());
        let edit = result.edit.unwrap();
        assert_eq!(edit.changes.len(), 1);
        assert_eq!(edit_at(&edit.changes, 0).uri.as_ref(), uri_string);
        assert_eq!(edit_at(&edit.changes, 0).edits.len(), 1);
        assert_eq!(edit_at(&edit.changes, 0).edits[0].new_text, "fixed");
        assert!(result.is_preferred);
    }

    /// A canonical temp base with `real/a.rs` and `link -> real`; the root
    /// sets that admit the `link` spelling: the configured symlink itself and
    /// the logical `$PWD` of a relative root.
    #[cfg(unix)]
    fn alias_root_sets() -> (tempfile::TempDir, std::path::PathBuf, Vec<WorkspaceRoots>) {
        use crate::bridge::ProcessCwd;

        let dir = tempfile::TempDir::new().unwrap();
        let base = dunce::canonicalize(dir.path()).unwrap();
        let real = base.join("real");
        fs::create_dir(&real).unwrap();
        fs::write(real.join("a.rs"), "fn main() {}").unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let roots = vec![
            WorkspaceRoots::from_paths(std::slice::from_ref(&link)).unwrap(),
            WorkspaceRoots::from_paths_with(&[std::path::PathBuf::from(".")], || {
                Ok(ProcessCwd::new(
                    real.clone(),
                    Some(link.clone().into_os_string()),
                ))
            })
            .unwrap(),
        ];
        (dir, link, roots)
    }

    /// #558: an edit whose URI uses an alias spelling of a root (configured
    /// symlink, logical `$PWD`) is kept, like `WorkspaceRoots::validate`
    /// would admit it; an unrelated URI is still dropped.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_convert_workspace_edit_keeps_alias_spelled_uri() {
        let (_dir, link, root_sets) = alias_root_sets();
        let alias_uri = crate::bridge::path_to_uri(&link.join("a.rs")).unwrap();
        let outside_uri = lsp_types::Uri::from("file:///definitely/elsewhere/b.rs");
        let text_edit = lsp_types::TextEdit {
            range: lsp_types::Range::default(),
            new_text: "x".to_string(),
        };

        for roots in root_sets {
            let edit = lsp_types::WorkspaceEdit {
                changes: Some(HashMap::from([
                    (alias_uri.clone(), vec![text_edit.clone()]),
                    (outside_uri.clone(), vec![text_edit.clone()]),
                ])),
                document_changes: None,
                change_annotations: None,
            };

            let (changes, dropped) = convert_workspace_edit(
                edit,
                &test_ctx(),
                &roots,
                "rename edit",
                &mut ItemBudget::new(),
            )
            .await;

            assert_eq!(changes.len(), 1);
            assert_eq!(edit_at(&changes, 0).uri.as_ref(), alias_uri.as_ref());
            assert_eq!(dropped.out_of_workspace, 1);
        }
    }

    /// Edits `path` through `roots` with a single-file `changes` map and
    /// returns how many entries were kept and how many were dropped as
    /// out-of-workspace.
    #[cfg(unix)]
    async fn convert_one_edit(roots: &WorkspaceRoots, path: &std::path::Path) -> (usize, usize) {
        let uri = crate::bridge::path_to_uri(path).unwrap();
        let edit = lsp_types::WorkspaceEdit {
            changes: Some(HashMap::from([(
                uri,
                vec![lsp_types::TextEdit {
                    range: lsp_types::Range::default(),
                    new_text: "x".to_string(),
                }],
            )])),
            document_changes: None,
            change_annotations: None,
        };
        let (changes, dropped) = convert_workspace_edit(
            edit,
            &test_ctx(),
            roots,
            "rename edit",
            &mut ItemBudget::new(),
        )
        .await;
        (changes.len(), dropped.out_of_workspace)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_edit_with_an_overlong_component_is_tallied_as_invalid_path() {
        let dir = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(dir.path()).unwrap();
        let roots = WorkspaceRoots::from_paths(std::slice::from_ref(&base)).unwrap();
        let overlong = base.join("a".repeat(300)).join("x.rs");

        let uri = crate::bridge::path_to_uri(&overlong).unwrap();
        let edit = lsp_types::WorkspaceEdit {
            changes: Some(HashMap::from([(
                uri,
                vec![lsp_types::TextEdit {
                    range: lsp_types::Range::default(),
                    new_text: "x".to_string(),
                }],
            )])),
            document_changes: None,
            change_annotations: None,
        };
        let (changes, dropped) = convert_workspace_edit(
            edit,
            &test_ctx(),
            &roots,
            "rename edit",
            &mut ItemBudget::new(),
        )
        .await;

        assert!(changes.is_empty());
        assert_eq!(dropped.invalid_path, 1);
        assert_eq!(dropped.out_of_workspace, 0);
    }

    /// Aliases are only a spelling aid: a symlink inside the workspace that
    /// points out, a retargeted alias, and a case-variant spelling are all
    /// dropped even though a lexical check would admit (or fold) them.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_convert_workspace_edit_drops_escaping_retargeted_and_case_variant_uris() {
        let (_dir, link, root_sets) = alias_root_sets();
        let base = link.parent().unwrap().to_path_buf();
        let real = base.join("real");
        let outside = base.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("secret.rs"), "").unwrap();
        std::os::unix::fs::symlink(&outside, real.join("out")).unwrap();

        for roots in &root_sets {
            for escaping in [
                link.join("out/secret.rs"),
                real.join("out/secret.rs"),
                base.join("REAL/a.rs"),
            ] {
                assert_eq!(
                    convert_one_edit(roots, &escaping).await,
                    (0, 1),
                    "{escaping:?}"
                );
            }
            assert_eq!(convert_one_edit(roots, &link.join("a.rs")).await, (1, 0));
        }

        let roots = WorkspaceRoots::from_paths(std::slice::from_ref(&link)).unwrap();
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert_eq!(
            convert_one_edit(&roots, &link.join("secret.rs")).await,
            (0, 1)
        );
    }

    /// #429: a `codeAction` response carrying only `documentChanges` (the
    /// array form some servers, e.g. rust-analyzer, use instead of the
    /// legacy `changes` map) must still populate the action's edit list
    /// rather than silently dropping it.
    #[tokio::test]
    async fn test_convert_code_action_with_document_changes_only() {
        use url::Url;

        let dir = tempfile::TempDir::new().unwrap();
        let file_path = dir.path().join("test.rs");
        fs::write(&file_path, "fn main() {}").unwrap();
        let uri_string = Url::from_file_path(&file_path).unwrap().to_string();
        let uri = lsp_types::Uri::from(uri_string.as_str());
        let text_document_edit = lsp_types::TextDocumentEdit {
            text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                version: Some(1),
                text_document_identifier: TextDocumentIdentifier { uri },
            },
            edits: vec![lsp_types::Edit::TextEdit(lsp_types::TextEdit {
                range: lsp_types::Range {
                    start: lsp_types::Position {
                        line: 0,
                        character: 0,
                    },
                    end: lsp_types::Position {
                        line: 0,
                        character: 5,
                    },
                },
                new_text: "fixed".to_string(),
            })],
        };

        let lsp_action = lsp_types::CodeAction {
            title: "Apply fix via documentChanges".to_string(),
            kind: Some(lsp_types::CodeActionKind::QuickFix),
            diagnostics: None,
            edit: Some(lsp_types::WorkspaceEdit {
                changes: None,
                document_changes: Some(vec![lsp_types::DocumentChange::TextDocumentEdit(
                    text_document_edit,
                )]),
                change_annotations: None,
            }),
            command: None,
            is_preferred: Some(true),
            disabled: None,
            tags: None,
            data: None,
        };

        let workspace_roots = WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap();
        let result = convert_code_action(
            lsp_action,
            &test_ctx(),
            &test_uri(),
            &workspace_roots,
            &mut ItemBudget::new(),
        )
        .await;
        assert!(result.edit.is_some());
        let edit = result.edit.unwrap();
        assert_eq!(edit.changes.len(), 1);
        assert_eq!(edit_at(&edit.changes, 0).uri.as_ref(), uri_string);
        assert_eq!(edit_at(&edit.changes, 0).edits.len(), 1);
        assert_eq!(edit_at(&edit.changes, 0).edits[0].new_text, "fixed");
        assert!(result.is_preferred);
    }

    /// #429 companion: when a `WorkspaceEdit` carries both `changes` and
    /// `documentChanges`, `changes` must win and `documentChanges` must be
    /// tallied as shadowed -- matching the precedence `convert_workspace_edit`
    /// already applies for `handle_rename`.
    #[tokio::test]
    async fn test_convert_code_action_document_changes_takes_precedence_over_changes() {
        use std::collections::HashMap;

        use url::Url;

        let dir = tempfile::TempDir::new().unwrap();
        let changes_path = dir.path().join("changes.rs");
        fs::write(&changes_path, "fn changes() {}").unwrap();
        let changes_uri_string = Url::from_file_path(&changes_path).unwrap().to_string();
        let changes_uri = lsp_types::Uri::from(changes_uri_string.as_str());
        let mut changes_map = HashMap::new();
        changes_map.insert(
            changes_uri,
            vec![lsp_types::TextEdit {
                range: lsp_types::Range {
                    start: lsp_types::Position {
                        line: 0,
                        character: 0,
                    },
                    end: lsp_types::Position {
                        line: 0,
                        character: 5,
                    },
                },
                new_text: "from_changes".to_string(),
            }],
        );

        let document_changes_path = dir.path().join("document_changes.rs");
        fs::write(&document_changes_path, "fn document_changes() {}").unwrap();
        let document_changes_uri_string = Url::from_file_path(&document_changes_path)
            .unwrap()
            .to_string();
        let document_changes_uri = lsp_types::Uri::from(document_changes_uri_string.as_str());
        let text_document_edit = lsp_types::TextDocumentEdit {
            text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                version: Some(1),
                text_document_identifier: TextDocumentIdentifier {
                    uri: document_changes_uri,
                },
            },
            edits: vec![lsp_types::Edit::TextEdit(lsp_types::TextEdit {
                range: lsp_types::Range {
                    start: lsp_types::Position {
                        line: 0,
                        character: 0,
                    },
                    end: lsp_types::Position {
                        line: 0,
                        character: 5,
                    },
                },
                new_text: "from_document_changes".to_string(),
            })],
        };

        let lsp_action = lsp_types::CodeAction {
            title: "Apply fix".to_string(),
            kind: Some(lsp_types::CodeActionKind::QuickFix),
            diagnostics: None,
            edit: Some(lsp_types::WorkspaceEdit {
                changes: Some(changes_map),
                document_changes: Some(vec![lsp_types::DocumentChange::TextDocumentEdit(
                    text_document_edit,
                )]),
                change_annotations: None,
            }),
            command: None,
            is_preferred: None,
            disabled: None,
            tags: None,
            data: None,
        };

        let workspace_roots = WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap();
        let result = convert_code_action(
            lsp_action,
            &test_ctx(),
            &test_uri(),
            &workspace_roots,
            &mut ItemBudget::new(),
        )
        .await;
        let edit = result.edit.unwrap();
        assert_eq!(
            edit.changes.len(),
            1,
            "only the `documentChanges` entry should be present"
        );
        assert_eq!(
            edit_at(&edit.changes, 0).uri.as_ref(),
            document_changes_uri_string
        );
        assert_eq!(
            edit_at(&edit.changes, 0).edits[0].new_text,
            "from_document_changes"
        );
        assert_eq!(
            edit.dropped.shadowed, 1,
            "a changes entry shadowed by documentChanges must be tallied (#498)"
        );
        assert_eq!(edit.dropped.out_of_workspace, 0);
    }

    /// #429 companion / #415 parity: a `documentChanges` entry whose URI
    /// falls outside every configured workspace root must be dropped, the
    /// same trust-boundary check `changes` entries already get.
    #[tokio::test]
    async fn test_convert_code_action_document_changes_drops_out_of_workspace_entry() {
        use url::Url;

        let dir = tempfile::TempDir::new().unwrap();
        let inside_path = dir.path().join("inside.rs");
        fs::write(&inside_path, "fn inside() {}").unwrap();
        let inside_uri_string = Url::from_file_path(&inside_path).unwrap().to_string();
        let inside_uri = lsp_types::Uri::from(inside_uri_string.as_str());
        let outside_uri = lsp_types::Uri::from("file:///outside/workspace/evil.rs");

        let make_edit = |uri: lsp_types::Uri, new_text: &str| {
            lsp_types::DocumentChange::TextDocumentEdit(lsp_types::TextDocumentEdit {
                text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                    version: Some(1),
                    text_document_identifier: TextDocumentIdentifier { uri },
                },
                edits: vec![lsp_types::Edit::TextEdit(lsp_types::TextEdit {
                    range: lsp_types::Range {
                        start: lsp_types::Position {
                            line: 0,
                            character: 0,
                        },
                        end: lsp_types::Position {
                            line: 0,
                            character: 3,
                        },
                    },
                    new_text: new_text.to_string(),
                })],
            })
        };

        let lsp_action = lsp_types::CodeAction {
            title: "Apply fix".to_string(),
            kind: Some(lsp_types::CodeActionKind::QuickFix),
            diagnostics: None,
            edit: Some(lsp_types::WorkspaceEdit {
                changes: None,
                document_changes: Some(vec![
                    make_edit(inside_uri, "fixed"),
                    make_edit(outside_uri, "evil"),
                ]),
                change_annotations: None,
            }),
            command: None,
            is_preferred: None,
            disabled: None,
            tags: None,
            data: None,
        };

        let workspace_roots = WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap();
        let result = convert_code_action(
            lsp_action,
            &test_ctx(),
            &test_uri(),
            &workspace_roots,
            &mut ItemBudget::new(),
        )
        .await;
        let edit = result.edit.unwrap();
        assert_eq!(
            edit.changes.len(),
            1,
            "the out-of-workspace entry must be dropped, not forwarded"
        );
        assert_eq!(edit_at(&edit.changes, 0).uri.as_ref(), inside_uri_string);
        assert_eq!(edit_at(&edit.changes, 0).edits[0].new_text, "fixed");
        assert_eq!(
            edit.dropped.out_of_workspace, 1,
            "the dropped out-of-workspace entry must be tallied so callers can tell the code action is incomplete"
        );
    }

    /// #971: a module rename arrives as text edits plus a file rename, and
    /// the server's order is what makes it applicable.
    #[tokio::test]
    async fn test_convert_workspace_edit_keeps_file_operations_in_server_order() {
        let dir = tempfile::TempDir::new().unwrap();
        let main = file_uri(&dir, "main.rs");
        let old_module = file_uri(&dir, "zq_mod.rs");
        let new_module = file_uri(&dir, "zq_new.rs");

        let (changes, dropped) = convert_json(
            &dir,
            serde_json::json!({"documentChanges": [
                json_text_document_edit(&main, &[json_edit("x")]),
                { "kind": "rename", "oldUri": old_module, "newUri": new_module,
                  "options": { "overwrite": false, "ignoreIfExists": true } },
                json_text_document_edit(&main, &[json_edit("y")]),
                { "kind": "create", "uri": file_uri(&dir, "new.rs") },
                { "kind": "delete", "uri": old_module, "options": { "recursive": true } },
            ]}),
        )
        .await;

        assert!(dropped.is_empty(), "{dropped:?}");
        let wire = serde_json::to_value(&changes).unwrap();
        assert_eq!(wire[0]["uri"], main);
        assert_eq!(
            wire[1],
            serde_json::json!({
                "kind": "rename", "old_uri": old_module, "new_uri": new_module,
                "overwrite": false, "ignore_if_exists": true,
            })
        );
        assert_eq!(wire[2]["edits"][0]["new_text"], "y");
        assert_eq!(wire[3]["kind"], "create");
        assert_eq!(
            wire[4],
            serde_json::json!({"kind": "delete", "uri": old_module, "recursive": true})
        );
    }

    /// #971: an operation is refused if any URI it names leaves the workspace
    /// or names a workspace root.
    #[tokio::test]
    async fn test_convert_workspace_edit_refuses_operations_outside_or_on_a_root() {
        let dir = tempfile::TempDir::new().unwrap();
        let inside = file_uri(&dir, "a.rs");
        let root = lsp_types::Uri::from(
            url::Url::from_directory_path(dir.path())
                .unwrap()
                .as_str()
                .trim_end_matches('/'),
        );
        let outside = "file:///outside/workspace/c.rs";

        let (changes, dropped) = convert_json(
            &dir,
            serde_json::json!({"documentChanges": [
                { "kind": "rename", "oldUri": inside, "newUri": outside },
                { "kind": "rename", "oldUri": outside, "newUri": inside },
                { "kind": "delete", "uri": root.as_ref() },
                { "kind": "rename", "oldUri": inside, "newUri": root.as_ref() },
            ]}),
        )
        .await;

        assert!(changes.is_empty(), "{changes:?}");
        assert_eq!(dropped.out_of_workspace, 4);
    }

    /// #971: roots, their ancestors and `.git` are off limits to file
    /// operations, by any spelling.
    #[tokio::test]
    async fn test_convert_workspace_edit_refuses_operations_on_protected_paths() {
        let dir = tempfile::TempDir::new().unwrap();
        let ws = canonical_dir(&dir);
        fs::create_dir_all(ws.join("sub/pkg")).unwrap();
        fs::create_dir_all(ws.join(".git")).unwrap();
        let roots = WorkspaceRoots::from_paths(&[ws.clone(), ws.join("sub/pkg")]).unwrap();
        let uri = |relative: &str| {
            url::Url::from_file_path(ws.join(relative))
                .unwrap()
                .to_string()
        };
        #[cfg_attr(not(unix), expect(unused_mut, reason = "symlinks are unix only here"))]
        let mut refused = vec![
            serde_json::json!({"kind": "delete", "uri": uri("sub"), "options": {"recursive": true}}),
            serde_json::json!({"kind": "delete", "uri": uri(".git")}),
            serde_json::json!({"kind": "create", "uri": uri(".git/hooks/x")}),
            serde_json::json!({"kind": "rename", "oldUri": uri("a.rs"), "newUri": uri(".GIT/a.rs")}),
        ];
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(ws.join("sub"), ws.join("link")).unwrap();
            refused.push(serde_json::json!({"kind": "delete", "uri": uri("link")}));
        }
        let allowed = [
            serde_json::json!({"kind": "delete", "uri": uri("sub/other.rs")}),
            serde_json::json!({"kind": "rename", "oldUri": uri("a.rs"), "newUri": uri("b.rs")}),
        ];
        let convert = async |operations: &[serde_json::Value]| {
            let edit =
                serde_json::from_value(serde_json::json!({"documentChanges": operations})).unwrap();
            convert_workspace_edit(
                edit,
                &test_ctx(),
                &roots,
                "rename edit",
                &mut ItemBudget::new(),
            )
            .await
        };

        for operation in &refused {
            let (changes, dropped) = convert(std::slice::from_ref(operation)).await;
            assert!(changes.is_empty(), "{operation}");
            assert_eq!(dropped.out_of_workspace, 1, "{operation}");
        }
        let (changes, dropped) = convert(&allowed).await;
        assert_eq!(changes.len(), 2, "{dropped:?}");
    }

    #[tokio::test]
    async fn test_convert_workspace_edit_charges_one_item_per_file_operation() {
        let dir = tempfile::TempDir::new().unwrap();
        let create = serde_json::json!({ "kind": "create", "uri": file_uri(&dir, "n.rs") });

        let (changes, dropped) = convert_json(
            &dir,
            serde_json::json!({
                "documentChanges": vec![create; super::super::navigation::MAX_NORMALIZED_LOCATIONS + 1]
            }),
        )
        .await;

        assert_eq!(
            changes.len(),
            super::super::navigation::MAX_NORMALIZED_LOCATIONS
        );
        assert_eq!(dropped.exceeds_item_cap, 1);
    }

    /// #475: when every entry in a `WorkspaceEdit` is filtered out, the
    /// resulting `changes` list is empty just like "nothing to rename" would
    /// be -- `dropped` is what makes the two cases distinguishable.
    #[tokio::test]
    async fn test_convert_workspace_edit_everything_dropped_is_distinguishable_from_no_edits() {
        use std::collections::HashMap;

        let outside_uri = lsp_types::Uri::from("file:///outside/workspace/evil.rs");
        let mut changes_map = HashMap::new();
        changes_map.insert(
            outside_uri,
            vec![lsp_types::TextEdit {
                range: lsp_types::Range {
                    start: lsp_types::Position {
                        line: 0,
                        character: 0,
                    },
                    end: lsp_types::Position {
                        line: 0,
                        character: 3,
                    },
                },
                new_text: "evil".to_string(),
            }],
        );
        let all_dropped_edit = lsp_types::WorkspaceEdit {
            changes: Some(changes_map),
            document_changes: None,
            change_annotations: None,
        };

        let dir = tempfile::TempDir::new().unwrap();
        let workspace_roots = WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap();
        let (changes, dropped) = convert_workspace_edit(
            all_dropped_edit,
            &test_ctx(),
            &workspace_roots,
            "rename edit",
            &mut ItemBudget::new(),
        )
        .await;
        assert!(changes.is_empty());
        assert!(
            !dropped.is_empty(),
            "an edit where everything was withheld must not look like an edit with nothing to do"
        );
        assert_eq!(dropped.out_of_workspace, 1);

        let no_op_edit = lsp_types::WorkspaceEdit {
            changes: None,
            document_changes: None,
            change_annotations: None,
        };
        let (changes, dropped) = convert_workspace_edit(
            no_op_edit,
            &test_ctx(),
            &workspace_roots,
            "rename edit",
            &mut ItemBudget::new(),
        )
        .await;
        assert!(changes.is_empty());
        assert!(
            dropped.is_empty(),
            "a genuinely empty edit must not be reported as having withheld anything"
        );
    }

    /// #475 M1: a `WorkspaceEdit` populating both `changes` and
    /// `documentChanges` with the same withheld entry must not tally it
    /// twice -- `changes` takes precedence, and a `documentChanges` entry
    /// mirroring one of its URIs is not tallied again.
    #[tokio::test]
    async fn test_convert_workspace_edit_changes_precedence_avoids_double_counting_drops() {
        use std::collections::HashMap;

        let outside_uri = lsp_types::Uri::from("file:///outside/workspace/evil.rs");
        let mut changes_map = HashMap::new();
        changes_map.insert(
            outside_uri.clone(),
            vec![lsp_types::TextEdit {
                range: lsp_types::Range {
                    start: lsp_types::Position {
                        line: 0,
                        character: 0,
                    },
                    end: lsp_types::Position {
                        line: 0,
                        character: 3,
                    },
                },
                new_text: "evil".to_string(),
            }],
        );

        let text_document_edit = lsp_types::TextDocumentEdit {
            text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                version: Some(1),
                text_document_identifier: TextDocumentIdentifier { uri: outside_uri },
            },
            edits: vec![lsp_types::Edit::TextEdit(lsp_types::TextEdit {
                range: lsp_types::Range {
                    start: lsp_types::Position {
                        line: 0,
                        character: 0,
                    },
                    end: lsp_types::Position {
                        line: 0,
                        character: 3,
                    },
                },
                new_text: "evil".to_string(),
            })],
        };

        let edit = lsp_types::WorkspaceEdit {
            changes: Some(changes_map),
            document_changes: Some(vec![lsp_types::DocumentChange::TextDocumentEdit(
                text_document_edit,
            )]),
            change_annotations: None,
        };

        let dir = tempfile::TempDir::new().unwrap();
        let workspace_roots = WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap();
        let (changes, dropped) = convert_workspace_edit(
            edit,
            &test_ctx(),
            &workspace_roots,
            "rename edit",
            &mut ItemBudget::new(),
        )
        .await;

        assert!(changes.is_empty());
        assert_eq!(
            dropped.out_of_workspace, 1,
            "documentChanges must be ignored entirely once changes is present, not merged in \
             and double-tallied"
        );
    }

    /// #475 M1: the source is chosen before filtering, so a `documentChanges`
    /// whose entries are all withheld does not fall back to `changes`.
    #[tokio::test]
    async fn test_convert_workspace_edit_precedence_keeps_drops_when_changes_would_succeed() {
        let dir = tempfile::TempDir::new().unwrap();

        let (changes, dropped) = convert_json(
            &dir,
            serde_json::json!({
                "changes": { file_uri(&dir, "kept.rs"): [json_edit("kept")] },
                "documentChanges": [
                    json_text_document_edit("file:///outside/workspace/one.rs", &[json_edit("a")]),
                    json_text_document_edit("file:///outside/workspace/two.rs", &[json_edit("b")]),
                ]
            }),
        )
        .await;

        assert!(changes.is_empty(), "{changes:?}");
        assert_eq!(dropped.out_of_workspace, 2);
        assert_eq!(dropped.shadowed, 1);
    }

    /// #475 M1 (second bug): `changes` can be present as a literally empty
    /// map (`"changes": {}`, legal per `lsp_types::WorkspaceEdit`) rather
    /// than omitted -- branching on `Option::is_some()` alone would treat
    /// that as "use `changes`", silently discarding a populated
    /// `documentChanges` and returning a result indistinguishable from
    /// "nothing to rename".
    #[tokio::test]
    async fn test_convert_workspace_edit_falls_back_to_document_changes_when_changes_map_is_present_but_empty()
     {
        use std::collections::HashMap;

        use url::Url;

        let dir = tempfile::TempDir::new().unwrap();
        let file_path = dir.path().join("kept.rs");
        fs::write(&file_path, "fn kept() {}").unwrap();
        let uri_string = Url::from_file_path(&file_path).unwrap().to_string();
        let uri = lsp_types::Uri::from(uri_string.as_str());

        let text_document_edit = lsp_types::TextDocumentEdit {
            text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                version: Some(1),
                text_document_identifier: TextDocumentIdentifier { uri },
            },
            edits: vec![lsp_types::Edit::TextEdit(lsp_types::TextEdit {
                range: lsp_types::Range {
                    start: lsp_types::Position {
                        line: 0,
                        character: 0,
                    },
                    end: lsp_types::Position {
                        line: 0,
                        character: 2,
                    },
                },
                new_text: "kept".to_string(),
            })],
        };

        let edit = lsp_types::WorkspaceEdit {
            changes: Some(HashMap::new()),
            document_changes: Some(vec![lsp_types::DocumentChange::TextDocumentEdit(
                text_document_edit,
            )]),
            change_annotations: None,
        };

        let workspace_roots = WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap();
        let (changes, dropped) = convert_workspace_edit(
            edit,
            &test_ctx(),
            &workspace_roots,
            "rename edit",
            &mut ItemBudget::new(),
        )
        .await;

        assert_eq!(
            changes.len(),
            1,
            "an empty-but-present `changes` map must not be treated as authoritative over a \
             populated documentChanges"
        );
        assert_eq!(edit_at(&changes, 0).uri.as_ref(), uri_string);
        assert!(dropped.is_empty());
    }

    /// #475: `RenameResult::dropped` must round-trip through the wire format
    /// used by MCP responses -- present with per-reason counts when something
    /// was withheld, and omitted entirely (not `"dropped":{}`) when nothing
    /// was, so existing clients that ignore unknown fields see no change.
    #[test]
    fn test_rename_result_dropped_field_serde_presence() {
        let clean = RenameResult {
            changes: vec![],
            dropped: DroppedEdits::default(),
            positions_degraded: None,
        };
        let clean_json = serde_json::to_value(&clean).unwrap();
        assert!(
            clean_json.get("dropped").is_none(),
            "an empty DroppedEdits must be omitted from the serialized result, not `dropped: {{}}`"
        );

        let incomplete = RenameResult {
            changes: vec![],
            dropped: DroppedEdits {
                out_of_workspace: 1,
                shadowed: 2,
                unsupported_snippet_edit: 0,
                ..DroppedEdits::default()
            },
            positions_degraded: None,
        };
        let incomplete_json = serde_json::to_value(&incomplete).unwrap();
        let dropped_json = incomplete_json
            .get("dropped")
            .expect("non-empty DroppedEdits must be serialized");
        assert_eq!(dropped_json["out_of_workspace"], 1);
        assert_eq!(dropped_json["shadowed"], 2);
        assert!(
            dropped_json.get("unsupported_snippet_edit").is_none(),
            "a zero-valued reason must itself be omitted per-field"
        );
    }

    #[tokio::test]
    async fn test_convert_code_action_with_command() {
        let lsp_action = lsp_types::CodeAction {
            title: "Run command".to_string(),
            kind: Some(lsp_types::CodeActionKind::Refactor),
            diagnostics: None,
            edit: None,
            command: Some(lsp_types::Command {
                title: "Execute refactor".to_string(),
                command: "refactor.extract".to_string(),
                arguments: Some(vec![serde_json::json!("arg1"), serde_json::json!(42)]),
                tooltip: None,
            }),
            is_preferred: None,
            disabled: None,
            tags: None,
            data: None,
        };

        let result = convert_code_action(
            lsp_action,
            &test_ctx(),
            &test_uri(),
            &WorkspaceRoots::default(),
            &mut ItemBudget::new(),
        )
        .await;
        assert!(result.command.is_some());
        let cmd = result.command.unwrap();
        assert_eq!(cmd.title, "Execute refactor");
        assert_eq!(cmd.command, "refactor.extract");
        assert_eq!(cmd.arguments.len(), 2);
    }

    /// End-to-end: `handle_code_actions` must surface
    /// `Error::WorkspaceIndexing` -- not an empty result -- while the routed
    /// server is still `Loading`, without reaching the fake LSP server.
    #[tokio::test(start_paused = true)]
    async fn test_handle_code_actions_returns_workspace_indexing_error_when_loading() {
        use std::sync::Arc;

        use tempfile::TempDir;
        use tokio::sync::Mutex;

        use crate::bridge::NotificationCache;
        use crate::config::ServerId;

        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities {
            code_action_provider: Some(lsp_types::CodeActionProvider::Bool(true)),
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
            .handle_code_actions(
                client_path(path.to_string_lossy().into_owned()),
                bounded(Position::at(1, 1), Position::at(1, 10)),
                None,
            )
            .await
            .unwrap_err();

        assert_matches!(
            err,
            Error::WorkspaceIndexing { server_id: id, .. } if id == server_id
        );
    }

    /// Companion: when the cache reports `Ready`, `handle_code_actions` must
    /// dispatch normally.
    #[tokio::test]
    async fn test_handle_code_actions_dispatches_when_indexing_ready() {
        use std::sync::Arc;

        use tempfile::TempDir;
        use tokio::io::BufReader;
        use tokio::sync::Mutex;

        use crate::bridge::NotificationCache;
        use crate::config::ServerId;

        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities {
            code_action_provider: Some(lsp_types::CodeActionProvider::Bool(true)),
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
                    .handle_code_actions(
                        client_path(path),
                        bounded(Position::at(1, 1), Position::at(1, 10)),
                        Some(CodeActionKindFilter::SourceOrganizeImports),
                    )
                    .await
            })
        };

        let mut wire = BufReader::new(&mut server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let request = read_framed_message(&mut wire).await;
        assert_eq!(request["method"], "textDocument/codeAction");
        assert_eq!(
            request["params"]["context"]["only"],
            serde_json::json!(["source.organizeImports"])
        );

        write_response(
            &mut server.read_half_stdin,
            &request["id"],
            serde_json::json!([]),
        )
        .await;

        let result = handle.await.unwrap().unwrap();
        assert!(result.actions.is_empty());
    }

    /// #432: an action returned with `data` but no `edit`, from a server
    /// advertising `codeActionProvider.resolveProvider: true`, must trigger
    /// a `codeAction/resolve` follow-up whose edit ends up in the result.
    #[tokio::test]
    async fn test_handle_code_actions_resolves_deferred_edit_when_supported() {
        use std::sync::Arc;

        use tempfile::TempDir;
        use tokio::io::BufReader;
        use tokio::sync::Mutex;
        use url::Url;

        use crate::bridge::NotificationCache;
        use crate::config::ServerId;

        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities {
            code_action_provider: Some(lsp_types::CodeActionProvider::CodeActionOptions(
                lsp_types::CodeActionOptions {
                    resolve_provider: Some(true),
                    ..Default::default()
                },
            )),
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

        let file_path = canonical_dir(&dir).join("main.rs");
        fs::write(&file_path, "fn main() {}").unwrap();
        let file_uri = Url::from_file_path(&file_path).unwrap().to_string();

        let handle = {
            let translator = Arc::clone(&translator);
            let path = file_path.to_str().unwrap().to_string();
            tokio::spawn(async move {
                translator
                    .handle_code_actions(
                        client_path(path),
                        bounded(Position::at(1, 1), Position::at(1, 10)),
                        None,
                    )
                    .await
            })
        };

        let mut wire = BufReader::new(&mut server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let request = read_framed_message(&mut wire).await;
        assert_eq!(request["method"], "textDocument/codeAction");

        write_response(
            &mut server.read_half_stdin,
            &request["id"],
            serde_json::json!([{
                "title": "Add missing import",
                "kind": "quickfix",
                "data": {"id": 42},
            }]),
        )
        .await;

        let resolve_request = read_framed_message(&mut wire).await;
        assert_eq!(resolve_request["method"], "codeAction/resolve");
        assert_eq!(resolve_request["params"]["title"], "Add missing import");

        let mut changes_map = serde_json::Map::new();
        changes_map.insert(
            file_uri,
            serde_json::json!([{
                "range": {
                    "start": {"line": 0, "character": 0},
                    "end": {"line": 0, "character": 0}
                },
                "newText": "use std::fmt;\n",
            }]),
        );

        write_response(
            &mut server.read_half_stdin,
            &resolve_request["id"],
            serde_json::json!({
                "title": "Add missing import",
                "kind": "quickfix",
                "data": {"id": 42},
                "edit": { "changes": changes_map }
            }),
        )
        .await;

        let result = handle.await.unwrap().unwrap();
        assert_eq!(result.actions.len(), 1);
        let edit = result.actions[0]
            .edit
            .as_ref()
            .expect("edit must be populated by codeAction/resolve");
        assert_eq!(edit.changes.len(), 1);
        assert_eq!(
            edit_at(&edit.changes, 0).edits[0].new_text,
            "use std::fmt;\n"
        );
    }

    /// #432 companion: a server that does not advertise
    /// `codeActionProvider.resolveProvider: true` must never receive a
    /// `codeAction/resolve` follow-up, even for an action with `data` but no
    /// `edit` -- the action is returned as-is, without an edit.
    #[tokio::test]
    async fn test_handle_code_actions_skips_resolve_when_not_supported() {
        use std::sync::Arc;
        use std::time::Duration;

        use tempfile::TempDir;
        use tokio::io::BufReader;
        use tokio::sync::Mutex;
        use tokio::time::timeout;

        use crate::bridge::NotificationCache;
        use crate::config::ServerId;

        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities {
            code_action_provider: Some(lsp_types::CodeActionProvider::Bool(true)),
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

        let file_path = dir.path().join("main.rs");
        fs::write(&file_path, "fn main() {}").unwrap();

        let handle = {
            let translator = Arc::clone(&translator);
            let path = file_path.to_str().unwrap().to_string();
            tokio::spawn(async move {
                translator
                    .handle_code_actions(
                        client_path(path),
                        bounded(Position::at(1, 1), Position::at(1, 10)),
                        None,
                    )
                    .await
            })
        };

        let mut wire = BufReader::new(&mut server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let request = read_framed_message(&mut wire).await;
        assert_eq!(request["method"], "textDocument/codeAction");

        write_response(
            &mut server.read_half_stdin,
            &request["id"],
            serde_json::json!([{
                "title": "Add missing import",
                "kind": "quickfix",
                "data": {"id": 42},
            }]),
        )
        .await;

        // No resolve request must ever arrive.
        let no_more_requests =
            timeout(Duration::from_millis(200), read_framed_message(&mut wire)).await;
        assert!(
            no_more_requests.is_err(),
            "codeAction/resolve must not be sent when resolveProvider is unset"
        );

        let result = handle.await.unwrap().unwrap();
        assert_eq!(result.actions.len(), 1);
        assert!(result.actions[0].edit.is_none());
    }

    /// #432: a `codeAction/resolve` request that comes back as a JSON-RPC
    /// error must not fail the whole `code_actions` call -- the action is
    /// still returned, just without an edit (`resolve_code_action`'s `Err`
    /// fallback).
    #[tokio::test]
    async fn test_handle_code_actions_falls_back_when_resolve_errors() {
        use std::sync::Arc;

        use tempfile::TempDir;
        use tokio::io::BufReader;
        use tokio::sync::Mutex;

        use crate::bridge::NotificationCache;
        use crate::config::ServerId;

        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities {
            code_action_provider: Some(lsp_types::CodeActionProvider::CodeActionOptions(
                lsp_types::CodeActionOptions {
                    resolve_provider: Some(true),
                    ..Default::default()
                },
            )),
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

        let file_path = dir.path().join("main.rs");
        fs::write(&file_path, "fn main() {}").unwrap();

        let handle = {
            let translator = Arc::clone(&translator);
            let path = file_path.to_str().unwrap().to_string();
            tokio::spawn(async move {
                translator
                    .handle_code_actions(
                        client_path(path),
                        bounded(Position::at(1, 1), Position::at(1, 10)),
                        None,
                    )
                    .await
            })
        };

        let mut wire = BufReader::new(&mut server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let request = read_framed_message(&mut wire).await;
        assert_eq!(request["method"], "textDocument/codeAction");

        write_response(
            &mut server.read_half_stdin,
            &request["id"],
            serde_json::json!([{
                "title": "Add missing import",
                "kind": "quickfix",
                "data": {"id": 42},
            }]),
        )
        .await;

        let resolve_request = read_framed_message(&mut wire).await;
        assert_eq!(resolve_request["method"], "codeAction/resolve");

        write_error_response(
            &mut server.read_half_stdin,
            &resolve_request["id"],
            -32603,
            "internal error",
        )
        .await;

        let result = handle.await.unwrap().unwrap();
        assert_eq!(result.actions.len(), 1);
        assert_eq!(result.actions[0].title, "Add missing import");
        assert!(
            result.actions[0].edit.is_none(),
            "a resolve error must not propagate, only leave the edit unset"
        );
    }

    /// #432 companion: an action already carrying `edit: Some(_)` must never
    /// be re-resolved, even when it also carries `data: Some(_)` against a
    /// `resolveProvider: true` server.
    #[tokio::test]
    async fn test_handle_code_actions_skips_resolve_when_edit_already_present() {
        use std::sync::Arc;
        use std::time::Duration;

        use tempfile::TempDir;
        use tokio::io::BufReader;
        use tokio::sync::Mutex;
        use tokio::time::timeout;
        use url::Url;

        use crate::bridge::NotificationCache;
        use crate::config::ServerId;

        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities {
            code_action_provider: Some(lsp_types::CodeActionProvider::CodeActionOptions(
                lsp_types::CodeActionOptions {
                    resolve_provider: Some(true),
                    ..Default::default()
                },
            )),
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

        let file_path = canonical_dir(&dir).join("main.rs");
        fs::write(&file_path, "fn main() {}").unwrap();
        let file_uri = Url::from_file_path(&file_path).unwrap().to_string();

        let handle = {
            let translator = Arc::clone(&translator);
            let path = file_path.to_str().unwrap().to_string();
            tokio::spawn(async move {
                translator
                    .handle_code_actions(
                        client_path(path),
                        bounded(Position::at(1, 1), Position::at(1, 10)),
                        None,
                    )
                    .await
            })
        };

        let mut wire = BufReader::new(&mut server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let request = read_framed_message(&mut wire).await;
        assert_eq!(request["method"], "textDocument/codeAction");

        let mut changes_map = serde_json::Map::new();
        changes_map.insert(
            file_uri,
            serde_json::json!([{
                "range": {
                    "start": {"line": 0, "character": 0},
                    "end": {"line": 0, "character": 0}
                },
                "newText": "use std::fmt;\n",
            }]),
        );

        write_response(
            &mut server.read_half_stdin,
            &request["id"],
            serde_json::json!([{
                "title": "Add missing import",
                "kind": "quickfix",
                "data": {"id": 42},
                "edit": { "changes": changes_map },
            }]),
        )
        .await;

        // No resolve request must ever arrive: the action already has an edit.
        let no_more_requests =
            timeout(Duration::from_millis(200), read_framed_message(&mut wire)).await;
        assert!(
            no_more_requests.is_err(),
            "codeAction/resolve must not be sent when edit is already present"
        );

        let result = handle.await.unwrap().unwrap();
        assert_eq!(result.actions.len(), 1);
        let edit = result.actions[0]
            .edit
            .as_ref()
            .expect("original edit must be preserved");
        assert_eq!(
            edit_at(&edit.changes, 0).edits[0].new_text,
            "use std::fmt;\n"
        );
    }

    /// #432 companion: an action with `data: None` must never be resolved,
    /// even against a `resolveProvider: true` server -- per LSP 3.16, `data`
    /// presence is what signals an action is resolvable.
    #[tokio::test]
    async fn test_handle_code_actions_skips_resolve_when_data_absent() {
        use std::sync::Arc;
        use std::time::Duration;

        use tempfile::TempDir;
        use tokio::io::BufReader;
        use tokio::sync::Mutex;
        use tokio::time::timeout;

        use crate::bridge::NotificationCache;
        use crate::config::ServerId;

        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities {
            code_action_provider: Some(lsp_types::CodeActionProvider::CodeActionOptions(
                lsp_types::CodeActionOptions {
                    resolve_provider: Some(true),
                    ..Default::default()
                },
            )),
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

        let file_path = dir.path().join("main.rs");
        fs::write(&file_path, "fn main() {}").unwrap();

        let handle = {
            let translator = Arc::clone(&translator);
            let path = file_path.to_str().unwrap().to_string();
            tokio::spawn(async move {
                translator
                    .handle_code_actions(
                        client_path(path),
                        bounded(Position::at(1, 1), Position::at(1, 10)),
                        None,
                    )
                    .await
            })
        };

        let mut wire = BufReader::new(&mut server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let request = read_framed_message(&mut wire).await;
        assert_eq!(request["method"], "textDocument/codeAction");

        write_response(
            &mut server.read_half_stdin,
            &request["id"],
            serde_json::json!([{
                "title": "Organize imports",
                "kind": "source.organizeImports",
            }]),
        )
        .await;

        // No resolve request must ever arrive: the action has no `data`.
        let no_more_requests =
            timeout(Duration::from_millis(200), read_framed_message(&mut wire)).await;
        assert!(
            no_more_requests.is_err(),
            "codeAction/resolve must not be sent when data is absent"
        );

        let result = handle.await.unwrap().unwrap();
        assert_eq!(result.actions.len(), 1);
        assert!(result.actions[0].edit.is_none());
    }

    /// `handle_rename` needs the same whole-workspace reference index as
    /// `get_references`; it must surface `Error::WorkspaceIndexing` -- not
    /// attempt a rename against a partial index -- while the routed server
    /// is still `Loading`, without reaching the fake LSP server.
    #[tokio::test(start_paused = true)]
    async fn test_handle_rename_returns_workspace_indexing_error_when_loading() {
        use std::sync::Arc;

        use tempfile::TempDir;
        use tokio::sync::Mutex;

        use crate::bridge::NotificationCache;
        use crate::config::ServerId;

        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities {
            rename_provider: Some(lsp_types::RenameProvider::Bool(true)),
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
        fs::write(&path, "fn old_name() {}").unwrap();

        let err = translator
            .handle_rename(
                client_path(path.to_string_lossy().into_owned()),
                Position::at(1, 4),
                NewName::new("new_name").unwrap(),
            )
            .await
            .unwrap_err();

        assert_matches!(
            err,
            Error::WorkspaceIndexing { server_id: id, .. } if id == server_id
        );
    }

    /// Companion: when the cache reports `Ready`, `handle_rename` must
    /// dispatch normally.
    #[tokio::test]
    async fn test_handle_rename_dispatches_when_indexing_ready() {
        use std::sync::Arc;

        use tempfile::TempDir;
        use tokio::io::BufReader;
        use tokio::sync::Mutex;

        use crate::bridge::NotificationCache;
        use crate::config::ServerId;

        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities {
            rename_provider: Some(lsp_types::RenameProvider::Bool(true)),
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
        fs::write(&path, "fn old_name() {}").unwrap();

        let handle = {
            let translator = Arc::clone(&translator);
            let path = path.to_string_lossy().to_string();
            tokio::spawn(async move {
                translator
                    .handle_rename(
                        client_path(path),
                        Position::at(1, 4),
                        NewName::new("new_name").unwrap(),
                    )
                    .await
            })
        };

        let mut wire = BufReader::new(&mut server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let request = read_framed_message(&mut wire).await;
        assert_eq!(request["method"], "textDocument/rename");

        write_response(
            &mut server.read_half_stdin,
            &request["id"],
            serde_json::Value::Null,
        )
        .await;

        let result = handle.await.unwrap().unwrap();
        assert!(result.changes.is_empty());
    }

    fn file_uri(dir: &tempfile::TempDir, name: &str) -> String {
        let path = dir.path().join(name);
        fs::write(&path, "fn f() {}").unwrap();
        url::Url::from_file_path(&path).unwrap().to_string()
    }

    fn json_edit(text: &str) -> serde_json::Value {
        serde_json::json!({
            "range": {
                "start": {"line": 0, "character": 0},
                "end": {"line": 0, "character": 1}
            },
            "newText": text
        })
    }

    fn json_snippet_edit() -> serde_json::Value {
        serde_json::json!({
            "range": {
                "start": {"line": 0, "character": 0},
                "end": {"line": 0, "character": 0}
            },
            "snippet": { "value": "x", "kind": "snippet" }
        })
    }

    fn json_text_document_edit(uri: &str, edits: &[serde_json::Value]) -> serde_json::Value {
        serde_json::json!({
            "textDocument": { "uri": uri, "version": 1 },
            "edits": edits
        })
    }

    async fn convert_json(
        dir: &tempfile::TempDir,
        edit: serde_json::Value,
    ) -> (Vec<WorkspaceChange>, DroppedEdits) {
        let edit: lsp_types::WorkspaceEdit = serde_json::from_value(edit).unwrap();
        let roots = WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap();
        convert_workspace_edit(
            edit,
            &test_ctx(),
            &roots,
            "rename edit",
            &mut ItemBudget::new(),
        )
        .await
    }

    /// #498 site 1: `changes` entries that `documentChanges` does not name
    /// must be tallied instead of vanishing.
    #[tokio::test]
    async fn test_convert_workspace_edit_tallies_changes_shadowed_by_document_changes() {
        let dir = tempfile::TempDir::new().unwrap();
        let only_in_changes = file_uri(&dir, "a.rs");
        let edited = file_uri(&dir, "b.rs");
        let renamed = file_uri(&dir, "c.rs");

        let (changes, dropped) = convert_json(
            &dir,
            serde_json::json!({
                "changes": {
                    only_in_changes: [json_edit("x")],
                    renamed.clone(): [json_edit("x")],
                },
                "documentChanges": [
                    json_text_document_edit(&edited, &[json_edit("y")]),
                    { "kind": "rename", "oldUri": renamed, "newUri": file_uri(&dir, "d.rs") }
                ]
            }),
        )
        .await;

        assert_eq!(changes.len(), 2);
        assert_eq!(edit_at(&changes, 0).uri.as_ref(), edited);
        assert_eq!(dropped.shadowed, 1);
        assert_eq!(dropped.out_of_workspace, 0);
    }

    /// #498 / #475 M1: a URI present in both fields is a mirror, not a drop.
    #[tokio::test]
    async fn test_convert_workspace_edit_mirrored_document_changes_are_not_tallied() {
        let dir = tempfile::TempDir::new().unwrap();
        let uri = file_uri(&dir, "a.rs");

        let (changes, dropped) = convert_json(
            &dir,
            serde_json::json!({
                "changes": { uri.clone(): [json_edit("x")] },
                "documentChanges": [json_text_document_edit(&uri, &[json_edit("x")])]
            }),
        )
        .await;

        assert_eq!(changes.len(), 1);
        assert!(dropped.is_empty(), "mirror tallied as a drop: {dropped:?}");
    }

    /// #498 site 2: an entry whose every edit was dropped is not listed, while
    /// one that arrived empty still round-trips.
    #[tokio::test]
    async fn test_convert_workspace_edit_omits_entry_whose_edits_were_all_dropped() {
        let dir = tempfile::TempDir::new().unwrap();
        let all_snippets = file_uri(&dir, "snippets.rs");
        let empty_on_arrival = file_uri(&dir, "empty.rs");

        let (changes, dropped) = convert_json(
            &dir,
            serde_json::json!({
                "documentChanges": [
                    json_text_document_edit(
                        &all_snippets,
                        &[json_snippet_edit(), json_snippet_edit()]
                    ),
                    json_text_document_edit(&empty_on_arrival, &[])
                ]
            }),
        )
        .await;

        assert_eq!(changes.len(), 1);
        assert_eq!(edit_at(&changes, 0).uri.as_ref(), empty_on_arrival);
        assert_eq!(dropped.unsupported_snippet_edit, 2);
    }

    fn json_edits(count: usize) -> Vec<serde_json::Value> {
        (0..count).map(|_| json_edit("x")).collect()
    }

    /// #487 M1: a file's edits are admitted whole or not at all, and files are
    /// considered in URI order, so the second of two files that jointly exceed
    /// the cap is the one dropped -- never a half-applied first file.
    #[tokio::test]
    async fn test_convert_workspace_edit_admits_files_whole_in_uri_order() {
        use super::super::navigation::MAX_NORMALIZED_LOCATIONS;

        let dir = tempfile::TempDir::new().unwrap();
        let first = file_uri(&dir, "a.rs");
        let second = file_uri(&dir, "b.rs");
        let per_file = MAX_NORMALIZED_LOCATIONS / 2 + 250;
        let edits = json_edits(per_file);

        let (changes, dropped) = convert_json(
            &dir,
            serde_json::json!({ "changes": { second: edits.clone(), first.clone(): edits } }),
        )
        .await;

        assert_eq!(changes.len(), 1);
        assert_eq!(edit_at(&changes, 0).uri.as_ref(), first);
        assert_eq!(edit_at(&changes, 0).edits.len(), per_file);
        assert_eq!(dropped.exceeds_item_cap, per_file);
    }

    /// #487: exactly `MAX_NORMALIZED_LOCATIONS` edits is within the cap.
    #[tokio::test]
    async fn test_convert_workspace_edit_exactly_at_cap_drops_nothing() {
        use super::super::navigation::MAX_NORMALIZED_LOCATIONS;

        let dir = tempfile::TempDir::new().unwrap();
        let uri = file_uri(&dir, "a.rs");

        let (changes, dropped) = convert_json(
            &dir,
            serde_json::json!({ "changes": { uri: json_edits(MAX_NORMALIZED_LOCATIONS) } }),
        )
        .await;

        assert_eq!(edit_at(&changes, 0).edits.len(), MAX_NORMALIZED_LOCATIONS);
        assert!(dropped.is_empty(), "{dropped:?}");
    }

    /// #487: one edit past the cap drops the whole file and counts every edit.
    #[tokio::test]
    async fn test_convert_workspace_edit_one_past_cap_drops_whole_file() {
        use super::super::navigation::MAX_NORMALIZED_LOCATIONS;

        let dir = tempfile::TempDir::new().unwrap();
        let uri = file_uri(&dir, "a.rs");

        let (changes, dropped) = convert_json(
            &dir,
            serde_json::json!({ "changes": { uri: json_edits(MAX_NORMALIZED_LOCATIONS + 1) } }),
        )
        .await;

        assert!(changes.is_empty());
        assert_eq!(dropped.exceeds_item_cap, MAX_NORMALIZED_LOCATIONS + 1);
    }

    /// #487 x #475 M1: a `changes` entry mirroring a `documentChanges` URI
    /// draws nothing from the budget, and a shadowed entry that is not a
    /// mirror is tallied as shadowed without counting against the cap.
    #[tokio::test]
    async fn test_convert_workspace_edit_mirror_and_shadowed_entries_spend_no_budget() {
        use super::super::navigation::MAX_NORMALIZED_LOCATIONS;

        let dir = tempfile::TempDir::new().unwrap();
        let mirrored = file_uri(&dir, "a.rs");
        let shadowed = file_uri(&dir, "b.rs");
        let full = json_edits(MAX_NORMALIZED_LOCATIONS);

        let (changes, dropped) = convert_json(
            &dir,
            serde_json::json!({
                "changes": { mirrored.clone(): full.clone(), shadowed: [json_edit("y")] },
                "documentChanges": [json_text_document_edit(&mirrored, &full)]
            }),
        )
        .await;

        assert_eq!(changes.len(), 1);
        assert_eq!(edit_at(&changes, 0).edits.len(), MAX_NORMALIZED_LOCATIONS);
        assert_eq!(dropped.exceeds_item_cap, 0);
        assert_eq!(dropped.shadowed, 1);
    }

    /// #487 S1: one budget is shared across every code action of a response,
    /// so N actions cannot each normalize a full cap's worth of edits.
    #[tokio::test]
    async fn test_convert_code_action_shares_budget_across_actions() {
        use super::super::navigation::MAX_NORMALIZED_LOCATIONS;

        let dir = tempfile::TempDir::new().unwrap();
        let uri = file_uri(&dir, "a.rs");
        let per_action = MAX_NORMALIZED_LOCATIONS / 2 + 250;
        let action = |title: &str| -> lsp_types::CodeAction {
            serde_json::from_value(serde_json::json!({
                "title": title,
                "edit": { "changes": { uri.clone(): json_edits(per_action) } }
            }))
            .unwrap()
        };
        let roots = WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap();
        let mut budget = ItemBudget::new();

        let first =
            convert_code_action(action("one"), &test_ctx(), &test_uri(), &roots, &mut budget).await;
        let second =
            convert_code_action(action("two"), &test_ctx(), &test_uri(), &roots, &mut budget).await;

        assert!(first.edit.unwrap().dropped.is_empty());
        let second_edit = second.edit.unwrap();
        assert!(second_edit.changes.is_empty());
        assert_eq!(second_edit.dropped.exceeds_item_cap, per_action);
        assert!(budget.truncated());
    }

    /// #487: a file reached after the budget is spent is left out entirely
    /// and counted, not listed with no edits.
    #[tokio::test]
    async fn test_convert_workspace_edit_skips_files_once_budget_is_spent() {
        use super::super::navigation::MAX_NORMALIZED_LOCATIONS;

        let dir = tempfile::TempDir::new().unwrap();
        let full = file_uri(&dir, "full.rs");
        let overflow = file_uri(&dir, "overflow.rs");
        let full_edits: Vec<_> = (0..MAX_NORMALIZED_LOCATIONS)
            .map(|_| json_edit("x"))
            .collect();

        let (changes, dropped) = convert_json(
            &dir,
            serde_json::json!({
                "documentChanges": [
                    json_text_document_edit(&full, &full_edits),
                    json_text_document_edit(&overflow, &[json_edit("y"), json_edit("z")])
                ]
            }),
        )
        .await;

        assert_eq!(changes.len(), 1);
        assert_eq!(edit_at(&changes, 0).uri.as_ref(), full);
        assert_eq!(dropped.exceeds_item_cap, 2);
    }

    /// #1005: sends the `context.diagnostics` of a code action request on
    /// line 1 for a cache holding what `owner` published at `version`.
    async fn context_diagnostics_sent(
        owner: &str,
        version: Option<i32>,
        lines: &[u32],
    ) -> Vec<serde_json::Value> {
        code_action_context("a.rs", "a.rs", owner, version, lines).await
    }

    async fn context_diagnostics_published_as(
        published: &str,
        file: &str,
    ) -> Vec<serde_json::Value> {
        code_action_context(published, file, "rust", Some(1), &[0]).await
    }

    async fn code_action_context(
        published: &str,
        file: &str,
        owner: &str,
        version: Option<i32>,
        lines: &[u32],
    ) -> Vec<serde_json::Value> {
        let dir = tempfile::TempDir::new().unwrap();
        let (translator, mut server) = translator_with_capabilities(
            &dir,
            &ServerId::from_static("rust"),
            lsp_types::ServerCapabilities {
                code_action_provider: Some(lsp_types::CodeActionProvider::Bool(true)),
                ..Default::default()
            },
        );
        let path = canonical_dir(&dir).join(file);
        fs::write(&path, "let a;\nlet b;\nlet c;\n").unwrap();
        let diagnostic = |index: usize, line: u32| lsp_types::Diagnostic {
            data: Some(serde_json::json!({ "fix": line, "index": index })),
            ..lsp_diag(
                line,
                3,
                lsp_types::DiagnosticSeverity::Error,
                "unused",
                None,
            )
        };
        let mut cache = NotificationCache::new();
        let canonical = crate::bridge::path_to_uri(&path).unwrap();
        let published = lsp_types::Uri::from(
            canonical
                .as_ref()
                .replace(&file.replace('@', "%40"), published)
                .replace(file, published),
        );
        cache.store_published_diagnostics(
            &ServerId::new(owner.to_owned()).unwrap(),
            &crate::bridge::resources::PublishedDiagnosticsUri::for_test(published, canonical),
            version,
            lines
                .iter()
                .enumerate()
                .map(|(index, &line)| diagnostic(index, line))
                .collect(),
        );
        let translator = translator
            .reconfigured(|builder| builder.with_notification_cache(Arc::new(Mutex::new(cache))));
        let file = client_path(path.to_string_lossy().into_owned());
        let handle = tokio::spawn(async move {
            translator
                .handle_code_actions(file, bounded(pos(1, 1), pos(1, 5)), None)
                .await
        });

        let mut wire = tokio::io::BufReader::new(&mut server.write_stdout);
        assert_eq!(
            read_framed_message(&mut wire).await["method"],
            "textDocument/didOpen"
        );
        let request = read_framed_message(&mut wire).await;
        assert_eq!(request["method"], "textDocument/codeAction");
        write_response(
            &mut server.read_half_stdin,
            &request["id"],
            serde_json::json!([]),
        )
        .await;
        handle.await.unwrap().unwrap();
        request["params"]["context"]["diagnostics"]
            .as_array()
            .unwrap()
            .clone()
    }

    #[tokio::test]
    async fn test_code_actions_send_the_overlapping_diagnostics_with_their_data() {
        for version in [Some(1), None] {
            let sent = context_diagnostics_sent("rust", version, &[0, 2]).await;

            assert_eq!(sent.len(), 1, "{sent:?}");
            assert_eq!(sent[0]["data"]["fix"], 0);
        }
    }

    #[tokio::test]
    async fn test_code_actions_send_no_stale_or_foreign_diagnostics() {
        assert_eq!(
            context_diagnostics_sent("rust", Some(7), &[0, 2]).await,
            Vec::<serde_json::Value>::new()
        );
        assert_eq!(
            context_diagnostics_sent("other", Some(1), &[0, 2]).await,
            Vec::<serde_json::Value>::new()
        );
    }

    #[tokio::test]
    async fn test_code_actions_send_at_most_the_context_cap() {
        let sent = context_diagnostics_sent("rust", Some(1), &[0; MAX_CONTEXT_DIAGNOSTICS + 6]);

        assert_eq!(sent.await.len(), MAX_CONTEXT_DIAGNOSTICS);
    }

    /// #1005: a server may publish under its own spelling of the file.
    #[tokio::test]
    async fn test_code_actions_find_diagnostics_published_under_another_spelling() {
        let sent = context_diagnostics_published_as("a%40b.rs", "a@b.rs").await;

        assert_eq!(sent.len(), 1, "{sent:?}");
    }

    #[tokio::test]
    async fn test_convert_workspace_edit_drops_text_edits_into_git_metadata() {
        let dir = tempfile::TempDir::new().unwrap();
        fs::create_dir(dir.path().join(".git")).unwrap();
        let config = file_uri(&dir, ".git/config");

        for edit in [
            serde_json::json!({"changes": {config.clone(): [json_edit("x")]}}),
            serde_json::json!({"documentChanges": [
                json_text_document_edit(&config, &[json_edit("x")])
            ]}),
        ] {
            let (changes, dropped) = convert_json(&dir, edit).await;

            assert!(changes.is_empty(), "{changes:?}");
            assert_eq!(dropped.out_of_workspace, 1);
        }
    }

    #[test]
    fn test_overlaps_counts_touching_ranges() {
        let range = |from: u32, to: u32| lsp_types::Range {
            start: lsp_types::Position {
                line: 0,
                character: from,
            },
            end: lsp_types::Position {
                line: 0,
                character: to,
            },
        };

        assert!(overlaps(range(0, 4), range(4, 4)));
        assert!(overlaps(range(2, 6), range(0, 3)));
        assert!(!overlaps(range(0, 2), range(3, 5)));
    }

    fn will_rename_capabilities(filters: &serde_json::Value) -> lsp_types::ServerCapabilities {
        serde_json::from_value(serde_json::json!({
            "workspace": { "fileOperations": { "willRename": { "filters": filters } } }
        }))
        .unwrap()
    }

    #[test]
    fn test_will_rename_filters_cover_only_matching_files() {
        let covers = |filter: serde_json::Value| {
            will_rename_covers(
                &will_rename_filters(&will_rename_capabilities(&serde_json::json!([filter]))),
                Path::new("/work/src/Main.rs"),
            )
        };

        assert!(covers(
            serde_json::json!({ "pattern": { "glob": "**/*.rs" } })
        ));
        assert!(covers(serde_json::json!({
            "scheme": "file",
            "pattern": { "glob": "**/*.{ts,rs}", "matches": "file" }
        })));
        assert!(covers(serde_json::json!({
            "pattern": { "glob": "**/main.rs", "options": { "ignoreCase": true } }
        })));
        for filter in [
            serde_json::json!({ "pattern": { "glob": "**/main.rs" } }),
            serde_json::json!({ "pattern": { "glob": "**/*.ts" } }),
            serde_json::json!({ "pattern": { "glob": "*.rs" } }),
            serde_json::json!({ "scheme": "untitled", "pattern": { "glob": "**/*.rs" } }),
            serde_json::json!({ "pattern": { "glob": "**/*.rs", "matches": "folder" } }),
            serde_json::json!({ "pattern": { "glob": "{" } }),
        ] {
            assert!(!covers(filter.clone()), "{filter}");
        }
        assert_eq!(
            will_rename_filters(&lsp_types::ServerCapabilities::default()),
            []
        );
    }

    #[test]
    fn test_will_rename_filters_past_the_cap_match_nothing() {
        let covers = |unmatched: usize| {
            let mut filters =
                vec![serde_json::json!({ "pattern": { "glob": "**/*.ts" } }); unmatched];
            filters.push(serde_json::json!({ "pattern": { "glob": "**/*.rs" } }));
            will_rename_covers(
                &will_rename_filters(&will_rename_capabilities(&filters.into())),
                Path::new("/work/src/main.rs"),
            )
        };

        assert!(covers(31));
        assert!(!covers(32));
    }

    #[tokio::test]
    async fn test_file_rename_edits_send_will_rename_and_drop_outside_edits() {
        use std::sync::Arc;
        use std::time::Duration;

        use tempfile::TempDir;
        use tokio::io::BufReader;
        use tokio::time::timeout;

        use crate::config::ServerId;

        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, mut server) = translator_with_capabilities(
            &dir,
            &server_id,
            will_rename_capabilities(&serde_json::json!([{ "pattern": { "glob": "**/*.rs" } }])),
        );
        let root = canonical_dir(&dir);
        let old_path = root.join("old.rs");
        fs::write(&old_path, "mod old;").unwrap();
        let new_path = root.join("moved").join("new.rs");

        let handle = {
            let translator = Arc::clone(&translator);
            let (old_path, new_path) = (old_path.clone(), new_path.clone());
            tokio::spawn(async move {
                translator
                    .handle_file_rename_edits(client_path(old_path), client_path(new_path))
                    .await
            })
        };

        let mut wire = BufReader::new(&mut server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let request = read_framed_message(&mut wire).await;
        assert_eq!(request["method"], "workspace/willRenameFiles");
        let old_uri = path_to_uri(&old_path).unwrap();
        assert_eq!(
            request["params"]["files"],
            serde_json::json!([{
                "oldUri": old_uri,
                "newUri": path_to_uri(&new_path).unwrap(),
            }])
        );

        let edit = serde_json::json!([{
            "range": {
                "start": {"line": 0, "character": 4},
                "end": {"line": 0, "character": 7}
            },
            "newText": "new"
        }]);
        let outside_uri = path_to_uri(&canonical_dir(&outside).join("lib.rs")).unwrap();
        write_response(
            &mut server.read_half_stdin,
            &request["id"],
            serde_json::json!({
                "changes": {
                    old_uri.as_ref() as &str: edit,
                    outside_uri.as_ref() as &str: edit,
                }
            }),
        )
        .await;

        let result = timeout(Duration::from_secs(2), handle)
            .await
            .expect("handler call should not hang")
            .unwrap()
            .unwrap();

        assert_eq!(result.changes.len(), 1);
        assert_eq!(edit_at(&result.changes, 0).edits[0].new_text, "new");
        assert_eq!(result.dropped.out_of_workspace, 1);
        assert!(!new_path.parent().unwrap().exists(), "nothing is written");
    }

    #[tokio::test]
    async fn test_file_rename_edits_refuse_bad_targets_and_uncovered_files() {
        use tempfile::TempDir;

        use crate::config::ServerId;
        use crate::error::{EchoedPath, Error};

        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, _server) = translator_with_capabilities(
            &dir,
            &server_id,
            will_rename_capabilities(
                &serde_json::json!([{ "pattern": { "glob": "**/covered.rs" } }]),
            ),
        );
        let root = canonical_dir(&dir);
        let covered = root.join("covered.rs");
        let uncovered = root.join("uncovered.rs");
        fs::write(&covered, "").unwrap();
        fs::write(&uncovered, "").unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        let rename = |old: &Path, new: PathBuf| {
            translator.handle_file_rename_edits(client_path(old), client_path(new))
        };

        let refused = rename(&uncovered, root.join("x.rs")).await.unwrap_err();
        assert_eq!(
            refused.to_string(),
            format!(
                "server 'rust' supports willRename, but no filter it registered covers {}",
                EchoedPath::new(&uncovered)
            )
        );
        for target in [
            canonical_dir(&outside).join("x.rs"),
            root.join(".git").join("x.rs"),
            root.clone().join(".git"),
        ] {
            assert_matches!(
                rename(&covered, target.clone()).await,
                Err(Error::PathOutsideWorkspace(_)),
                "{}",
                target.display()
            );
        }
        assert_matches!(
            rename(&covered, root.join("sub")).await,
            Err(Error::NotARegularFile(_))
        );
        #[cfg(unix)]
        for (link, to) in [("escaping.rs", "there.rs"), ("dangling.rs", "gone.rs")] {
            fs::write(outside.path().join("there.rs"), "").unwrap();
            let link = root.join(link);
            std::os::unix::fs::symlink(outside.path().join(to), &link).unwrap();
            assert_matches!(
                rename(&covered, link.clone()).await,
                Err(Error::PathOutsideWorkspace(_)),
                "{}",
                link.display()
            );
        }
        // Windows reports a path through a file as missing and resolves `..` lexically.
        #[cfg(unix)]
        for target in [
            covered.join("x.rs"),
            root.join("sub").join("..").join("x.rs"),
        ] {
            assert_matches!(
                rename(&covered, target.clone()).await,
                Err(Error::MalformedPath { .. }),
                "{}",
                target.display()
            );
        }
        assert_matches!(
            rename(&root.join("missing.rs"), root.join("x.rs")).await,
            Err(Error::FileIo { .. })
        );
    }

    #[tokio::test]
    async fn test_file_rename_edits_keep_the_new_file_name_as_written() {
        use std::sync::Arc;

        use tempfile::TempDir;
        use tokio::io::BufReader;

        use crate::config::ServerId;

        // `Old.rs` already names `old.rs` on a case-insensitive file system.
        for new_name in ["Old.rs", "link.rs"] {
            let dir = TempDir::new().unwrap();
            let server_id = ServerId::from_static("rust");
            let (translator, mut server) = translator_with_capabilities(
                &dir,
                &server_id,
                will_rename_capabilities(
                    &serde_json::json!([{ "pattern": { "glob": "**/*.rs" } }]),
                ),
            );
            let root = canonical_dir(&dir);
            let old_path = root.join("old.rs");
            fs::write(&old_path, "").unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(&old_path, root.join("link.rs")).unwrap();
            let new_path = root.join(new_name);
            let handle = {
                let translator = Arc::clone(&translator);
                let (old_path, new_path) = (old_path.clone(), new_path.clone());
                tokio::spawn(async move {
                    translator
                        .handle_file_rename_edits(client_path(old_path), client_path(new_path))
                        .await
                })
            };

            let mut wire = BufReader::new(&mut server.write_stdout);
            let opened = read_framed_message(&mut wire).await;
            assert_eq!(opened["method"], "textDocument/didOpen");
            let request = read_framed_message(&mut wire).await;

            assert_eq!(
                request["params"]["files"][0]["newUri"],
                serde_json::json!(path_to_uri(&new_path).unwrap()),
                "{new_name}"
            );
            handle.abort();
        }
    }

    /// Renames `old.rs` against a server that starts loading once the file is
    /// opened and answers with one edit; when `load_ends`, it then ends the load
    /// and answers the repeated request with two.
    async fn file_rename_during_a_load(load_ends: bool) -> Result<RenameResult> {
        use std::time::Duration;

        use tempfile::TempDir;
        use tokio::io::BufReader;
        use tokio::time::timeout;

        use crate::config::ServerId;
        use crate::test_lsp::write_notification;

        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, mut server) = translator_with_capabilities(
            &dir,
            &server_id,
            will_rename_capabilities(&serde_json::json!([{ "pattern": { "glob": "**/*.rs" } }])),
        );
        let root = canonical_dir(&dir);
        let old_path = root.join("old.rs");
        fs::write(&old_path, "mod old;").unwrap();
        let uri = path_to_uri(&old_path).unwrap();
        let answer = |edits: usize| {
            let edit = serde_json::json!({
                "range": {
                    "start": {"line": 0, "character": 4},
                    "end": {"line": 0, "character": 7}
                },
                "newText": "new"
            });
            serde_json::json!({ "changes": { uri.as_ref() as &str: vec![edit; edits] } })
        };

        let handle = tokio::spawn(async move {
            translator
                .handle_file_rename_edits(client_path(old_path), client_path(root.join("new.rs")))
                .await
        });

        let mut wire = BufReader::new(&mut server.write_stdout);
        let writer = &mut server.read_half_stdin;
        let progress = |kind: &str| serde_json::json!({ "token": "load", "value": { "kind": kind, "title": "Loading" } });
        assert_eq!(
            read_framed_message(&mut wire).await["method"],
            "textDocument/didOpen"
        );
        write_notification(writer, "$/progress", progress("begin")).await;
        let first = read_framed_message(&mut wire).await;
        write_response(writer, &first["id"], answer(1)).await;
        if load_ends {
            write_notification(writer, "$/progress", progress("end")).await;
            let second = read_framed_message(&mut wire).await;
            assert_eq!(second["method"], "workspace/willRenameFiles");
            write_response(writer, &second["id"], answer(2)).await;
        }

        timeout(Duration::from_mins(10), handle)
            .await
            .expect("handler call should not hang")
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn test_file_rename_edits_are_asked_again_after_a_load() {
        let result = file_rename_during_a_load(true).await.unwrap();

        assert_eq!(edit_at(&result.changes, 0).edits.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn test_file_rename_edits_fail_while_the_load_does_not_end() {
        assert_matches!(
            file_rename_during_a_load(false).await,
            Err(Error::WorkspaceIndexing { .. })
        );
    }
}
