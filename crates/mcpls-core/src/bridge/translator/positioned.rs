//! The request shape shared by every position-taking tool: gate and open the
//! document, convert the MCP position into the server's encoding, build the
//! LSP params, send, and keep the document alive for response conversion.

use std::time::Duration;

use lsp_types::{
    CallHierarchyIncomingCallsParams, CallHierarchyOutgoingCallsParams, CallHierarchyPrepareParams,
    CodeActionContext, CodeActionParams, CompletionContext, CompletionParams, DeclarationParams,
    DefinitionParams, DocumentDiagnosticParams, DocumentFormattingParams, DocumentHighlightParams,
    DocumentRangeFormattingParams, DocumentSymbolParams, FoldingRangeParams, FormattingOptions,
    HoverParams, ImplementationParams, InlayHintParams, PartialResultParams, PrepareRenameParams,
    ReferenceContext, ReferenceParams, RenameParams, SelectionRangeParams, SignatureHelpParams,
    TextDocumentIdentifier, TextDocumentPositionParams, TypeDefinitionParams,
    TypeHierarchyPrepareParams, TypeHierarchySubtypesParams, TypeHierarchySupertypesParams,
    WorkDoneProgressParams,
};
use tokio::time::Instant;
use tracing::debug;

use super::Translator;
use super::dto::{CheckedHierarchyItem, Position, PositionRange};
use super::encoding_ctx::EncodingCtx;
use super::hierarchy::{LspHierarchyItem, hierarchy_item_to_lsp};
use super::routing::{Capability, DisclosedCapability, IndexingGate, PreparedDocument};
use crate::bridge::{ClientPath, Indexed, IndexingSignal, disclosing};
use crate::config::ServerId;
use crate::error::{Error, ErrorChain, Result};
use crate::lsp::{ColdAnchor, LoadBasis, LoadWindow, LspClient, ProgressMark, UnclassifiedError};
use crate::util::deadline_after;

/// The timeout applied to a request carrying these params.
///
/// Every request sent through [`PositionedCall`], [`DisclosedDocument`] or
/// [`budgeted`] (the workspace symbol search in `symbols.rs` and the code action
/// resolve in `edits.rs`) reads its timeout here, so a request kind with its
/// own budget (completion) cannot lose it on one of the paths.
pub(super) trait RequestTimeout {
    /// The timeout for this request on `client`.
    fn timeout(client: &LspClient) -> Duration {
        client.request_timeout()
    }
}

impl RequestTimeout for lsp_types::WorkspaceSymbolParams {}

impl RequestTimeout for lsp_types::CodeAction {
    fn timeout(client: &LspClient) -> Duration {
        client.code_action_resolve_timeout()
    }
}

/// Sends the request `R` with the timeout its params carry.
///
/// # Errors
///
/// Returns an error if the LSP request fails.
pub(super) async fn budgeted<R>(client: &LspClient, params: R::Params) -> Result<R::Result>
where
    R: lsp_types::Request,
    R::Params: RequestTimeout,
{
    client
        .request_typed::<R>(params, <R::Params as RequestTimeout>::timeout(client))
        .await
}

/// As [`budgeted`], but keeps the failure's classification for a caller that
/// tells a server's rejection from an operational error.
pub(super) async fn budgeted_classified<R>(
    client: &LspClient,
    params: R::Params,
) -> std::result::Result<R::Result, UnclassifiedError>
where
    R: lsp_types::Request,
    R::Params: RequestTimeout,
{
    client
        .request_typed_classified::<R>(params, <R::Params as RequestTimeout>::timeout(client))
        .await
}

/// LSP request params built from a resolved document position.
///
/// Implemented once per position-taking request so [`Translator::position_request`]
/// builds every one of them through the same path.
pub(super) trait FromPosition: RequestTimeout + Sized {
    /// Request-specific input beyond the position (`()` when there is none).
    type Extra;

    /// Builds the params from the converted position, defaulting the
    /// work-done and partial-result progress fields.
    fn from_position(position: TextDocumentPositionParams, extra: Self::Extra) -> Self;
}

macro_rules! from_position_work_done {
    ($($params:ty),+ $(,)?) => {$(
        impl RequestTimeout for $params {}

        impl FromPosition for $params {
            type Extra = ();

            fn from_position(text_document_position_params: TextDocumentPositionParams, (): ()) -> Self {
                Self {
                    text_document_position_params,
                    work_done_progress_params: WorkDoneProgressParams::default(),
                }
            }
        }
    )+};
}

macro_rules! from_position_with_partial {
    ($($params:ty),+ $(,)?) => {$(
        impl RequestTimeout for $params {}

        impl FromPosition for $params {
            type Extra = ();

            fn from_position(text_document_position_params: TextDocumentPositionParams, (): ()) -> Self {
                Self {
                    text_document_position_params,
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                }
            }
        }
    )+};
}

from_position_work_done!(
    HoverParams,
    CallHierarchyPrepareParams,
    TypeHierarchyPrepareParams,
    PrepareRenameParams,
);

from_position_with_partial!(
    DefinitionParams,
    ImplementationParams,
    TypeDefinitionParams,
    DeclarationParams,
    DocumentHighlightParams,
);

impl RequestTimeout for ReferenceParams {}

impl FromPosition for ReferenceParams {
    type Extra = ReferenceContext;

    fn from_position(
        text_document_position_params: TextDocumentPositionParams,
        context: ReferenceContext,
    ) -> Self {
        Self {
            text_document_position_params,
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
            context,
        }
    }
}

impl RequestTimeout for CompletionParams {
    fn timeout(client: &LspClient) -> Duration {
        client.completion_timeout()
    }
}

impl FromPosition for CompletionParams {
    type Extra = Option<CompletionContext>;

    fn from_position(
        text_document_position_params: TextDocumentPositionParams,
        context: Option<CompletionContext>,
    ) -> Self {
        Self {
            text_document_position_params,
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
            context,
        }
    }
}

impl RequestTimeout for SignatureHelpParams {}

impl FromPosition for SignatureHelpParams {
    type Extra = ();

    fn from_position(text_document_position_params: TextDocumentPositionParams, (): ()) -> Self {
        Self {
            text_document_position_params,
            work_done_progress_params: WorkDoneProgressParams::default(),
            context: None,
        }
    }
}

impl RequestTimeout for SelectionRangeParams {}

impl FromPosition for SelectionRangeParams {
    type Extra = ();

    fn from_position(text_document_position_params: TextDocumentPositionParams, (): ()) -> Self {
        Self {
            text_document: text_document_position_params.text_document,
            positions: vec![text_document_position_params.position],
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        }
    }
}

impl RequestTimeout for RenameParams {}

impl RequestTimeout for InlayHintParams {}

impl FromPosition for RenameParams {
    type Extra = String;

    fn from_position(
        text_document_position_params: TextDocumentPositionParams,
        new_name: String,
    ) -> Self {
        Self {
            text_document_position_params,
            new_name,
            work_done_progress_params: WorkDoneProgressParams::default(),
        }
    }
}

/// LSP request params for a request about a whole document.
///
/// The whole-document counterpart of [`FromPosition`], implemented once per
/// request so [`document_request`] builds each of them, and picks its timeout,
/// through the same path.
pub(super) trait FromDocument: RequestTimeout + Sized {
    /// Request-specific input beyond the document (`()` when there is none).
    type Extra;

    /// Builds the params for `text_document`, defaulting the work-done and
    /// partial-result progress fields.
    fn from_document(text_document: TextDocumentIdentifier, extra: Self::Extra) -> Self;
}

impl RequestTimeout for FoldingRangeParams {}

impl FromDocument for FoldingRangeParams {
    type Extra = ();

    fn from_document(text_document: TextDocumentIdentifier, (): ()) -> Self {
        Self {
            text_document,
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        }
    }
}

impl RequestTimeout for DocumentSymbolParams {}

impl FromDocument for DocumentSymbolParams {
    type Extra = ();

    fn from_document(text_document: TextDocumentIdentifier, (): ()) -> Self {
        Self {
            text_document,
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        }
    }
}

impl RequestTimeout for DocumentDiagnosticParams {}

impl FromDocument for DocumentDiagnosticParams {
    type Extra = ();

    fn from_document(text_document: TextDocumentIdentifier, (): ()) -> Self {
        Self {
            text_document,
            identifier: None,
            previous_result_id: None,
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        }
    }
}

impl RequestTimeout for DocumentFormattingParams {}

impl FromDocument for DocumentFormattingParams {
    type Extra = FormattingOptions;

    fn from_document(text_document: TextDocumentIdentifier, options: FormattingOptions) -> Self {
        Self {
            text_document,
            options,
            work_done_progress_params: WorkDoneProgressParams::default(),
        }
    }
}

/// The params of the whole-document request `R` for `doc`.
fn document_params<R>(
    doc: &PreparedDocument,
    extra: <R::Params as FromDocument>::Extra,
) -> R::Params
where
    R: lsp_types::Request,
    R::Params: FromDocument,
{
    R::Params::from_document(
        TextDocumentIdentifier {
            uri: doc.uri().clone(),
        },
        extra,
    )
}

/// Sends the whole-document request `R` for `doc` with the timeout its params
/// carry.
///
/// # Errors
///
/// Returns an error if the LSP request fails.
pub(super) async fn document_request<R>(
    doc: &PreparedDocument,
    extra: <R::Params as FromDocument>::Extra,
) -> Result<R::Result>
where
    R: lsp_types::Request,
    R::Params: FromDocument,
{
    budgeted::<R>(doc.client(), document_params::<R>(doc, extra)).await
}

/// As [`document_request`], but keeps the failure's classification for a
/// caller that tells a server's rejection from an operational error.
pub(super) async fn document_request_classified<R>(
    doc: &PreparedDocument,
    extra: <R::Params as FromDocument>::Extra,
) -> std::result::Result<R::Result, UnclassifiedError>
where
    R: lsp_types::Request,
    R::Params: FromDocument,
{
    budgeted_classified::<R>(doc.client(), document_params::<R>(doc, extra)).await
}

/// LSP request params built from a resolved document range.
///
/// The range counterpart of [`FromPosition`], implemented once per
/// range-taking request so [`Translator::range_call`] builds each of them
/// through the same path.
pub(super) trait FromRange: RequestTimeout + Sized {
    /// Request-specific input beyond the range (`()` when there is none).
    type Extra;

    /// Builds the params from the converted range, defaulting the work-done
    /// and partial-result progress fields.
    fn from_range(
        text_document: TextDocumentIdentifier,
        range: lsp_types::Range,
        extra: Self::Extra,
    ) -> Self;
}

impl FromRange for InlayHintParams {
    type Extra = ();

    fn from_range(text_document: TextDocumentIdentifier, range: lsp_types::Range, (): ()) -> Self {
        Self {
            text_document,
            range,
            work_done_progress_params: WorkDoneProgressParams::default(),
        }
    }
}

impl RequestTimeout for DocumentRangeFormattingParams {}

impl FromRange for DocumentRangeFormattingParams {
    type Extra = FormattingOptions;

    fn from_range(
        text_document: TextDocumentIdentifier,
        range: lsp_types::Range,
        options: FormattingOptions,
    ) -> Self {
        Self {
            text_document,
            range,
            options,
            work_done_progress_params: WorkDoneProgressParams::default(),
        }
    }
}

impl RequestTimeout for CodeActionParams {}

impl FromRange for CodeActionParams {
    type Extra = CodeActionContext;

    fn from_range(
        text_document: TextDocumentIdentifier,
        range: lsp_types::Range,
        context: CodeActionContext,
    ) -> Self {
        Self {
            text_document,
            range,
            context,
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        }
    }
}

/// LSP request params that walk one level around a hierarchy item.
pub(super) trait FromItem: RequestTimeout + Sized {
    /// The LSP item type the params carry.
    type Item: From<LspHierarchyItem>;

    /// Builds the params around `item`, defaulting the progress fields.
    fn from_item(item: Self::Item) -> Self;
}

macro_rules! from_item_with_partial {
    ($($params:ty => $item:ty),+ $(,)?) => {$(
        impl RequestTimeout for $params {}

        impl FromItem for $params {
            type Item = $item;

            fn from_item(item: $item) -> Self {
                Self {
                    item,
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                }
            }
        }
    )+};
}

from_item_with_partial!(
    CallHierarchyIncomingCallsParams => lsp_types::CallHierarchyItem,
    CallHierarchyOutgoingCallsParams => lsp_types::CallHierarchyItem,
    TypeHierarchySupertypesParams => lsp_types::TypeHierarchyItem,
    TypeHierarchySubtypesParams => lsp_types::TypeHierarchyItem,
);

/// A request whose indexing state is disclosed rather than gated on, tied to
/// the capability it needs so the two cannot be paired wrongly.
pub(super) trait DisclosedRequest: lsp_types::Request {
    /// The capability the routed server must advertise.
    const CAPABILITY: DisclosedCapability;
}

macro_rules! disclosed_requests {
    ($($request:ty => $capability:ident),+ $(,)?) => {$(
        impl DisclosedRequest for $request {
            const CAPABILITY: DisclosedCapability = DisclosedCapability::$capability;
        }
    )+};
}

disclosed_requests!(
    lsp_types::SignatureHelpRequest => SignatureHelp,
    lsp_types::InlayHintRequest => InlayHints,
    lsp_types::CallHierarchyPrepareRequest => CallHierarchy,
    lsp_types::TypeHierarchyPrepareRequest => TypeHierarchy,
);

/// A go-to-location request, tied to the capability it is gated on.
pub(super) trait GotoRequest: lsp_types::Request {
    /// The capability the routed server must advertise and index for.
    const CAPABILITY: Capability;
}

/// A hierarchy-walking request over an item, tied to the capability it is
/// gated on.
pub(super) trait ItemRequest: SettledRequest {
    /// The capability the routed server must advertise and index for.
    const CAPABILITY: Capability;
}

macro_rules! capability_requests {
    ($trait:ident: $($request:ty => $capability:ident),+ $(,)?) => {$(
        impl $trait for $request {
            const CAPABILITY: Capability = Capability::$capability;
        }
    )+};
}

capability_requests!(GotoRequest:
    lsp_types::DefinitionRequest => Definition,
    lsp_types::ImplementationRequest => Implementation,
    lsp_types::TypeDefinitionRequest => TypeDefinition,
    lsp_types::DeclarationRequest => Declaration,
);

capability_requests!(ItemRequest:
    lsp_types::CallHierarchyIncomingCallsRequest => CallHierarchy,
    lsp_types::CallHierarchyOutgoingCallsRequest => CallHierarchy,
    lsp_types::TypeHierarchySupertypesRequest => TypeHierarchy,
    lsp_types::TypeHierarchySubtypesRequest => TypeHierarchy,
);

/// What a request that overlapped project loading does when no settled answer
/// can be had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unsettled {
    /// Fail with the retryable [`Error::WorkspaceIndexing`]: a partial answer
    /// would be applied to the workspace.
    Fail,
    /// Return the best answer received.
    Answer,
}

/// A request whose answer is partial while the server is loading the project.
pub(super) trait SettledRequest: lsp_types::Request {
    /// See [`Unsettled`].
    const UNSETTLED: Unsettled;

    /// Whether `result` names nothing: `null`, or an empty list or edit.
    fn is_empty(result: &Self::Result) -> bool;

    /// The work-done progress fields of `params`, where the request token goes;
    /// `None` when the params carry none.
    fn work_done(params: &mut Self::Params) -> Option<&mut WorkDoneProgressParams>;
}

/// Whether a workspace edit answer names nothing.
pub(super) fn edit_is_empty(edit: Option<&lsp_types::WorkspaceEdit>) -> bool {
    edit.is_none_or(|edit| {
        edit.changes
            .as_ref()
            .is_none_or(|changes| changes.values().all(Vec::is_empty))
            && edit.document_changes.as_ref().is_none_or(Vec::is_empty)
    })
}

impl SettledRequest for lsp_types::RenameRequest {
    const UNSETTLED: Unsettled = Unsettled::Fail;

    fn work_done(params: &mut Self::Params) -> Option<&mut WorkDoneProgressParams> {
        Some(&mut params.work_done_progress_params)
    }

    fn is_empty(result: &Self::Result) -> bool {
        edit_is_empty(result.as_ref())
    }
}

macro_rules! settled_lists {
    ($($request:ty),+ $(,)?) => {$(
        impl SettledRequest for $request {
            const UNSETTLED: Unsettled = Unsettled::Answer;

            fn is_empty(result: &Self::Result) -> bool {
                result.as_ref().is_none_or(Vec::is_empty)
            }

            fn work_done(params: &mut Self::Params) -> Option<&mut WorkDoneProgressParams> {
                Some(&mut params.work_done_progress_params)
            }
        }
    )+};
}

settled_lists!(
    lsp_types::ReferencesRequest,
    lsp_types::CallHierarchyIncomingCallsRequest,
    lsp_types::CallHierarchyOutgoingCallsRequest,
    lsp_types::TypeHierarchySupertypesRequest,
    lsp_types::TypeHierarchySubtypesRequest,
);

/// Whether a settled request got an answer its load state vouches for.
///
/// Ordered so that [`Ord::max`] of two keeps the worse.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Settlement {
    /// The server was not loading when it answered.
    Settled,
    /// The answer may come from a partial index.
    Unsettled,
}

/// A settled result is flagged exactly when the load window could not vouch for
/// it. The tracker is not sampled: a server's per-request progress reads as
/// loading for a moment after it ends.
impl From<Settlement> for IndexingSignal {
    fn from(settlement: Settlement) -> Self {
        Self {
            indexing_in_progress: settlement == Settlement::Unsettled,
        }
    }
}

/// The result of a request that waits out a server load, with how it ended.
#[derive(Debug)]
pub(super) struct Settled<T> {
    pub(super) result: T,
    pub(super) settlement: Settlement,
}

/// A sent positioned request's result, with the encoding context and the
/// document it was made against.
///
/// Holds the document so its in-flight guard outlives response conversion;
/// bind the whole value until the response is converted.
#[derive(Debug)]
#[must_use = "dropping the document makes it evictable while the response is converted"]
pub(super) struct Positioned<T, D = PreparedDocument> {
    pub(super) result: T,
    pub(super) ctx: EncodingCtx,
    pub(super) doc: D,
}

/// A positioned request ready to send.
#[must_use = "a positioned call does nothing until sent"]
pub(super) struct PositionedCall<R: lsp_types::Request> {
    pub(super) doc: PreparedDocument,
    pub(super) ctx: EncodingCtx,
    pub(super) params: R::Params,
}

impl<R> PositionedCall<R>
where
    R: lsp_types::Request,
    R::Params: FromPosition,
{
    /// Sends the request and returns its result.
    ///
    /// # Errors
    ///
    /// Returns an error if the LSP request fails.
    pub(super) async fn send(self) -> Result<Positioned<R::Result>> {
        let result = budgeted::<R>(self.doc.client(), self.params).await?;
        Ok(Positioned {
            result,
            ctx: self.ctx,
            doc: self.doc,
        })
    }

    /// As [`Self::send`], but keeps the failure's classification for a caller
    /// that tells a server's rejection from an operational error.
    pub(super) async fn send_classified(
        self,
    ) -> Positioned<std::result::Result<R::Result, UnclassifiedError>> {
        let result = budgeted_classified::<R>(self.doc.client(), self.params).await;
        Positioned {
            result,
            ctx: self.ctx,
            doc: self.doc,
        }
    }
}

/// A range request ready to send, whose params may still be completed from
/// the opened document.
#[must_use = "a range call does nothing until sent"]
pub(super) struct RangeCall<R: lsp_types::Request> {
    pub(super) doc: PreparedDocument,
    ctx: EncodingCtx,
    pub(super) params: R::Params,
}

impl<R> RangeCall<R>
where
    R: lsp_types::Request,
    R::Params: FromRange,
{
    /// Sends the request and returns its result.
    ///
    /// # Errors
    ///
    /// Returns an error if the LSP request fails.
    pub(super) async fn send(self) -> Result<Positioned<R::Result>> {
        let result = budgeted::<R>(self.doc.client(), self.params).await?;
        Ok(Positioned {
            result,
            ctx: self.ctx,
            doc: self.doc,
        })
    }
}

/// A document opened for a name-resolving tool that does not gate on indexing
/// readiness but must report it (#668).
///
/// Exposes no client: the only way to query the server is [`Self::request`],
/// which samples the indexing state around the call and returns an
/// [`Indexed`] answer, so the `indexing_in_progress` flag cannot be omitted.
#[must_use = "dropping the document makes it evictable mid-request"]
pub(super) struct DisclosedDocument<'a> {
    translator: &'a Translator,
    doc: PreparedDocument,
}

impl<'a> DisclosedDocument<'a> {
    pub(super) const fn new(translator: &'a Translator, doc: PreparedDocument) -> Self {
        Self { translator, doc }
    }

    pub(super) const fn server_id(&self) -> &ServerId {
        self.doc.server_id()
    }

    pub(super) const fn uri(&self) -> &lsp_types::Uri {
        self.doc.uri()
    }

    /// Sends `params` and pairs the response with the indexing state sampled
    /// before and after, so a read that overlapped indexing is flagged even
    /// when indexing ends mid-request.
    ///
    /// # Errors
    ///
    /// Returns an error if the LSP request fails.
    pub(super) async fn request<R>(&self, params: R::Params) -> Result<Indexed<R::Result>>
    where
        R: lsp_types::Request,
        R::Params: RequestTimeout,
    {
        let client = self.doc.client();
        let (result, indexing) = disclosing::<IndexingSignal, _>(
            self.translator.notification_cache.as_deref(),
            Some(self.server_id()),
            budgeted::<R>(client, params),
        )
        .await;
        Ok(Indexed::new(result?, indexing))
    }
}

impl std::fmt::Debug for DisclosedDocument<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DisclosedDocument")
            .field("doc", &self.doc)
            .finish_non_exhaustive()
    }
}

impl Translator {
    async fn positioned_params<P: FromPosition>(
        &self,
        server_id: &ServerId,
        uri: &lsp_types::Uri,
        position: Position,
        extra: P::Extra,
    ) -> (EncodingCtx, P) {
        let ctx = self.encoding_ctx(server_id);
        let params = P::from_position(
            TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: ctx.to_lsp(uri, position).await,
            },
            extra,
        );
        (ctx, params)
    }

    /// Gates and opens `file_path`, converts `position`, and builds the
    /// request, without sending it.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::prepare_positioned_document`].
    pub(super) async fn position_call<R>(
        &self,
        file_path: &ClientPath,
        position: Position,
        indexing_gate: IndexingGate,
        extra: <R::Params as FromPosition>::Extra,
    ) -> Result<PositionedCall<R>>
    where
        R: lsp_types::Request,
        R::Params: FromPosition,
    {
        let doc = self
            .prepare_positioned_document(file_path, indexing_gate, &[position])
            .await?;
        let (ctx, params) = self
            .positioned_params::<R::Params>(doc.server_id(), doc.uri(), position, extra)
            .await;
        Ok(PositionedCall { doc, ctx, params })
    }

    /// [`Self::position_call`], then send.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::position_call`] and [`PositionedCall::send`].
    pub(super) async fn position_request<R>(
        &self,
        file_path: &ClientPath,
        position: Position,
        indexing_gate: IndexingGate,
        extra: <R::Params as FromPosition>::Extra,
    ) -> Result<Positioned<R::Result>>
    where
        R: lsp_types::Request,
        R::Params: FromPosition,
    {
        self.position_call::<R>(file_path, position, indexing_gate, extra)
            .await?
            .send()
            .await
    }

    /// As [`Self::position_request`], but through [`Self::settled_request`].
    ///
    /// # Errors
    ///
    /// The errors of [`Self::position_call`] and [`Self::settled_request`].
    pub(super) async fn position_request_settled<R>(
        &self,
        file_path: &ClientPath,
        position: Position,
        indexing_gate: IndexingGate,
        extra: <R::Params as FromPosition>::Extra,
    ) -> Result<Positioned<Settled<R::Result>>>
    where
        R: SettledRequest,
        R::Params: FromPosition + Clone,
    {
        let started = Instant::now();
        let PositionedCall { doc, ctx, params } = self
            .position_call::<R>(file_path, position, indexing_gate, extra)
            .await?;
        let result = self.settled_request::<R>(&doc, params, started).await?;
        Ok(Positioned { result, ctx, doc })
    }

    /// As [`Self::position_request_settled`], for a tool whose result cannot
    /// say that it is partial.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::position_request_settled`], and
    /// [`Error::WorkspaceIndexing`] when the answer cannot be vouched for.
    pub(super) async fn position_request_vouched<R>(
        &self,
        file_path: &ClientPath,
        position: Position,
        indexing_gate: IndexingGate,
        extra: <R::Params as FromPosition>::Extra,
    ) -> Result<Positioned<R::Result>>
    where
        R: SettledRequest,
        R::Params: FromPosition + Clone,
    {
        let started = Instant::now();
        let Positioned {
            result: Settled { result, settlement },
            ctx,
            doc,
        } = self
            .position_request_settled::<R>(file_path, position, indexing_gate, extra)
            .await?;
        match settlement {
            Settlement::Settled => Ok(Positioned { result, ctx, doc }),
            Settlement::Unsettled => Err(Error::WorkspaceIndexing {
                server_id: doc.server_id().clone(),
                elapsed_secs: started.elapsed().as_secs(),
            }),
        }
    }

    /// Sends `params` and answers only once the server's load state vouches for
    /// the answer.
    ///
    /// The indexing gate cannot see this: the project load starts with the
    /// `didOpen` of the same call, and the tracker learns of it too late. A
    /// server that announces nothing is held back for the cold window first.
    /// Every wait ends one indexing-ready timeout after `started`, the start
    /// of the call, so the gate and these waits share that bound.
    ///
    /// # Errors
    ///
    /// Returns an error if the LSP request fails. Under [`Unsettled::Fail`],
    /// returns [`Error::WorkspaceIndexing`] if the answer cannot be vouched
    /// for.
    pub(super) async fn settled_request<R>(
        &self,
        doc: &PreparedDocument,
        params: R::Params,
        started: Instant,
    ) -> Result<Settled<R::Result>>
    where
        R: SettledRequest,
        R::Params: RequestTimeout + Clone,
    {
        let client = doc.client();
        if !self.settles(doc.server_id()).await {
            return budgeted::<R>(client, tokened::<R>(params))
                .await
                .map(|result| Settled {
                    result,
                    settlement: Settlement::Settled,
                });
        }
        let window = client.load_window();
        let still_indexing = || Error::WorkspaceIndexing {
            server_id: doc.server_id().clone(),
            elapsed_secs: started.elapsed().as_secs(),
        };
        let deadline = deadline_after(started, self.indexing_ready_timeout);

        let warm = self.wait_out_cold_window(window, started, deadline).await;
        if !warm && R::UNSETTLED == Unsettled::Fail {
            return Err(still_indexing());
        }
        let (result, idle) = ask_until_idle::<R>(
            client,
            doc.progress_mark(),
            params,
            deadline,
            still_indexing,
        )
        .await?;
        let settlement = if warm && idle == Idle::Reached && !window.is_open(LoadBasis::Active) {
            Settlement::Settled
        } else {
            Settlement::Unsettled
        };
        match (settlement, R::UNSETTLED) {
            (Settlement::Unsettled, Unsettled::Fail) => Err(still_indexing()),
            _ => Ok(Settled { result, settlement }),
        }
    }

    /// Waits, until `deadline`, for a server about to be asked for symbols to
    /// know its files; returns `false` when it still may not.
    ///
    /// A server whose indexing policy is disabled is not waited for.
    pub(super) async fn wait_for_enumeration(
        &self,
        server_id: &ServerId,
        client: &LspClient,
        deadline: Instant,
    ) -> bool {
        !self.settles(server_id).await
            || self
                .wait_out_cold_window(client.load_window(), Instant::now(), deadline)
                .await
    }

    /// Waits until the server is warm or `deadline`; returns whether it is.
    ///
    /// See [`LoadWindow::wait_warm`]; the cold window runs from `initialized`.
    async fn wait_out_cold_window(
        &self,
        window: &LoadWindow,
        started: Instant,
        deadline: Instant,
    ) -> bool {
        let from = match window.cold_anchor() {
            ColdAnchor::Pending => started,
            ColdAnchor::Since(at) => at,
        };
        let Some(window_ends) = from.checked_add(self.cold_window) else {
            return false;
        };
        window.wait_warm(window_ends, deadline).await
    }

    async fn settles(&self, server_id: &ServerId) -> bool {
        match &self.notification_cache {
            Some(cache) => cache.lock().await.settles(server_id),
            None => true,
        }
    }

    /// As [`Self::position_request`] for a name-resolving tool that discloses
    /// indexing instead of gating on it; the result is [`Indexed`].
    ///
    /// # Errors
    ///
    /// The errors of [`Self::prepare_disclosed_document`] and
    /// [`DisclosedDocument::request`].
    pub(super) async fn disclosed_position_request<R>(
        &self,
        file_path: &ClientPath,
        position: Position,
        extra: <R::Params as FromPosition>::Extra,
    ) -> Result<Positioned<Indexed<R::Result>, DisclosedDocument<'_>>>
    where
        R: DisclosedRequest,
        R::Params: FromPosition,
    {
        let doc = self
            .prepare_disclosed_document(file_path, R::CAPABILITY, &[position])
            .await?;
        let (ctx, params) = self
            .positioned_params::<R::Params>(doc.server_id(), doc.uri(), position, extra)
            .await;
        let result = doc.request::<R>(params).await?;
        Ok(Positioned { result, ctx, doc })
    }
    async fn ranged_params<P: FromRange>(
        &self,
        server_id: &ServerId,
        uri: &lsp_types::Uri,
        range: PositionRange,
        extra: P::Extra,
    ) -> (EncodingCtx, P) {
        let ctx = self.encoding_ctx(server_id);
        let lsp_range = ctx.denormalize_range(uri, range).await;
        let params = P::from_range(
            TextDocumentIdentifier { uri: uri.clone() },
            lsp_range,
            extra,
        );
        (ctx, params)
    }

    /// Gates and opens `file_path`, converts `range`, and builds the request,
    /// without sending it.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::prepare_positioned_document`].
    pub(super) async fn range_call<R>(
        &self,
        file_path: &ClientPath,
        indexing_gate: IndexingGate,
        range: PositionRange,
        extra: <R::Params as FromRange>::Extra,
    ) -> Result<RangeCall<R>>
    where
        R: lsp_types::Request,
        R::Params: FromRange,
    {
        let doc = self
            .prepare_positioned_document(file_path, indexing_gate, &[range.start(), range.end()])
            .await?;
        let (ctx, params) = self
            .ranged_params::<R::Params>(doc.server_id(), doc.uri(), range, extra)
            .await;
        Ok(RangeCall { doc, ctx, params })
    }

    /// As [`Self::range_call`] and send, for a name-resolving tool that discloses
    /// indexing instead of gating on it; the result is [`Indexed`].
    ///
    /// # Errors
    ///
    /// The errors of [`Self::prepare_disclosed_document`] and
    /// [`DisclosedDocument::request`].
    pub(super) async fn disclosed_range_request<R>(
        &self,
        file_path: &ClientPath,
        range: PositionRange,
        extra: <R::Params as FromRange>::Extra,
    ) -> Result<Positioned<Indexed<R::Result>, DisclosedDocument<'_>>>
    where
        R: DisclosedRequest,
        R::Params: FromRange,
    {
        let doc = self
            .prepare_disclosed_document(file_path, R::CAPABILITY, &[range.start(), range.end()])
            .await?;
        let (ctx, params) = self
            .ranged_params::<R::Params>(doc.server_id(), doc.uri(), range, extra)
            .await;
        let result = doc.request::<R>(params).await?;
        Ok(Positioned { result, ctx, doc })
    }
    /// Resolves, gates and queries one level around a hierarchy `item`.
    ///
    /// The returned document's URI is the canonical one the request carried,
    /// not the client's raw spelling (`sym/../f`) that could resolve elsewhere
    /// on the server's side.
    ///
    /// # Errors
    ///
    /// Returns an error if the item's URI is not a workspace file, the
    /// document cannot be gated or opened, or the LSP request fails.
    pub(super) async fn item_request<R>(
        &self,
        item: CheckedHierarchyItem,
    ) -> Result<Positioned<Settled<R::Result>>>
    where
        R: ItemRequest,
        R::Params: FromItem + Clone,
    {
        let started = Instant::now();
        let path = self.parse_file_uri(item.uri()).await?;
        let doc = self
            .prepare_gated_document_for_path(&path, IndexingGate::Required(R::CAPABILITY))
            .await?;
        let ctx = self.encoding_ctx(doc.server_id());
        let lsp_item = hierarchy_item_to_lsp(item, doc.uri().clone(), &ctx).await;
        let params = R::Params::from_item(lsp_item);
        let result = if R::CAPABILITY.is_cross_file() {
            self.settled_request::<R>(&doc, params, started).await?
        } else {
            Settled {
                result: budgeted::<R>(doc.client(), params).await?,
                settlement: Settlement::Settled,
            }
        };
        Ok(Positioned { result, ctx, doc })
    }
}

/// Which load basis a request of this kind waits on.
const fn wait_basis(unsettled: Unsettled) -> LoadBasis {
    match unsettled {
        Unsettled::Fail => LoadBasis::Active,
        Unsettled::Answer => LoadBasis::Begun,
    }
}

/// `params` with a fresh work-done token, so that the progress a server wraps
/// around this one request is told from a project load (#1023).
fn tokened<R: SettledRequest>(mut params: R::Params) -> R::Params {
    if let Some(work_done) = R::work_done(&mut params) {
        work_done.work_done_token = Some(LspClient::request_progress_token());
    }
    params
}

/// Whether the server was out of load when it gave an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Idle {
    /// No part of the answer was cut short by a load.
    Reached,
    /// The load was still running, or began, when the answer was given.
    TimedOut,
}

impl Idle {
    const fn reached_if(reached: bool) -> Self {
        if reached {
            Self::Reached
        } else {
            Self::TimedOut
        }
    }
}

/// Sends `params`, and sends them once more if the server was loading while it
/// answered -- work already open, or begun since the document was synced: it
/// may have answered from a partial index. Returns the best answer and whether
/// the server was idle when it gave it.
///
/// A second answer that is empty never replaces a non-empty first one: a
/// server that is still loading, or retrying after "content modified",
/// answers `null` for what it has just resolved.
///
/// # Errors
///
/// Returns an error if the first request fails, or if the second fails under
/// [`Unsettled::Fail`]. A first request the server rejects while it is loading
/// is not an error yet: see [`resend_after_load`].
async fn ask_until_idle<R>(
    client: &LspClient,
    mark: ProgressMark,
    params: R::Params,
    deadline: Instant,
    still_indexing: impl Fn() -> Error,
) -> Result<(R::Result, Idle)>
where
    R: SettledRequest,
    R::Params: RequestTimeout + Clone,
{
    let window = client.load_window();
    let basis = wait_basis(R::UNSETTLED);

    let loading = window.is_open(basis);
    // A rejection is a load's whenever work still reports, whatever the request
    // is willing to wait for.
    let reporting = window.is_open(LoadBasis::Active);
    let first = match budgeted_classified::<R>(client, tokened::<R>(params.clone())).await {
        Ok(first) => first,
        Err(error) => {
            let during_load = error.server_error().is_some()
                && (reporting || window.began_since(mark) || window.is_open(LoadBasis::Active));
            if !during_load {
                return Err(error.surface());
            }
            debug!(
                error = %ErrorChain(&error.handled()),
                "rejected while loading, asking again once idle"
            );
            return resend_after_load::<R>(client, params, deadline, still_indexing).await;
        }
    };
    if !loading && !window.began_since(mark) && !window.is_open(basis) {
        return Ok((first, Idle::Reached));
    }
    if !window.wait_idle(deadline, basis).await {
        return Ok((first, Idle::TimedOut));
    }

    // Work that begins and ends within the resend is the server's own
    // per-request progress and does not count.
    let loading = window.is_open(basis);
    match (
        budgeted::<R>(client, tokened::<R>(params)).await,
        R::UNSETTLED,
    ) {
        (Ok(second), _) if R::is_empty(&second) && !R::is_empty(&first) => {
            Ok((first, Idle::TimedOut))
        }
        (Ok(second), unsettled) => Ok((
            second,
            Idle::reached_if(!(unsettled == Unsettled::Fail && loading)),
        )),
        // ASSUMPTION: a failed resend must not add an error these tools did not have.
        (Err(error), Unsettled::Answer) => {
            debug!(%error, "resend failed, returning the first answer");
            Ok((first, Idle::TimedOut))
        }
        (Err(error), Unsettled::Fail) => Err(error),
    }
}

/// Asks a server that rejected a request during a load once more when the load
/// has ended; the answer is complete as far as this request goes.
///
/// # Errors
///
/// `still_indexing` if the load does not end by `deadline` or the server
/// rejects again while loading, since there is no answer to return; otherwise
/// the server's own error.
async fn resend_after_load<R>(
    client: &LspClient,
    params: R::Params,
    deadline: Instant,
    still_indexing: impl Fn() -> Error,
) -> Result<(R::Result, Idle)>
where
    R: SettledRequest,
    R::Params: RequestTimeout,
{
    let window = client.load_window();
    let basis = wait_basis(R::UNSETTLED);
    if !window.wait_idle(deadline, basis).await {
        return Err(still_indexing());
    }
    match budgeted_classified::<R>(client, tokened::<R>(params)).await {
        Ok(answer) => Ok((answer, Idle::Reached)),
        Err(error)
            if error.server_error().is_some()
                && (window.is_open(LoadBasis::Active) || Instant::now() >= deadline) =>
        {
            debug!(error = %ErrorChain(&error.handled()), "still rejected while loading");
            Err(still_indexing())
        }
        Err(error) => Err(error.surface()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn position_params() -> TextDocumentPositionParams {
        TextDocumentPositionParams {
            text_document: TextDocumentIdentifier {
                uri: lsp_types::Uri::from("file:///ws/a.rs"),
            },
            position: lsp_types::Position {
                line: 3,
                character: 7,
            },
        }
    }

    #[test]
    fn test_from_range_builds_params_for_each_range_request() {
        let range = lsp_types::Range {
            start: lsp_types::Position {
                line: 1,
                character: 2,
            },
            end: lsp_types::Position {
                line: 3,
                character: 4,
            },
        };
        let document = position_params().text_document;

        let hints = InlayHintParams::from_range(document.clone(), range, ());
        assert_eq!(hints.range, range);
        assert_eq!(hints.text_document, document);

        let format = DocumentRangeFormattingParams::from_range(
            document.clone(),
            range,
            FormattingOptions {
                tab_size: 2,
                insert_spaces: true,
                ..Default::default()
            },
        );
        assert_eq!(format.range, range);
        assert_eq!(format.options.tab_size, 2);

        let actions = CodeActionParams::from_range(
            document,
            range,
            CodeActionContext {
                diagnostics: vec![],
                only: None,
                trigger_kind: None,
            },
        );
        assert_eq!(actions.range, range);
    }

    #[test]
    fn test_from_document_builds_params_for_each_document_request() {
        let document = position_params().text_document;

        let folding = FoldingRangeParams::from_document(document.clone(), ());
        assert_eq!(folding.text_document, document);

        let symbols = DocumentSymbolParams::from_document(document.clone(), ());
        assert_eq!(symbols.text_document, document);

        let pull = DocumentDiagnosticParams::from_document(document.clone(), ());
        assert_eq!(pull.text_document, document);
        assert!(pull.identifier.is_none() && pull.previous_result_id.is_none());

        let format = DocumentFormattingParams::from_document(
            document.clone(),
            FormattingOptions {
                tab_size: 8,
                insert_spaces: false,
                ..Default::default()
            },
        );
        assert_eq!(format.text_document, document);
        assert_eq!(format.options.tab_size, 8);
    }

    #[test]
    fn test_selection_range_params_carry_the_single_position() {
        let params = SelectionRangeParams::from_position(position_params(), ());
        assert_eq!(params.text_document, position_params().text_document);
        assert_eq!(params.positions, [position_params().position]);
    }

    #[test]
    fn test_request_kinds_are_tied_to_their_capability() {
        assert_eq!(
            <lsp_types::SignatureHelpRequest as DisclosedRequest>::CAPABILITY,
            DisclosedCapability::SignatureHelp
        );
        assert_eq!(
            <lsp_types::TypeHierarchyPrepareRequest as DisclosedRequest>::CAPABILITY,
            DisclosedCapability::TypeHierarchy
        );
        assert_eq!(
            <lsp_types::DeclarationRequest as GotoRequest>::CAPABILITY,
            Capability::Declaration
        );
        assert_eq!(
            <lsp_types::TypeHierarchySubtypesRequest as ItemRequest>::CAPABILITY,
            Capability::TypeHierarchy
        );
    }

    #[test]
    fn test_from_position_keeps_position_for_progress_only_params() {
        let params = HoverParams::from_position(position_params(), ());
        assert_eq!(params.text_document_position_params, position_params());
    }

    #[test]
    fn test_from_position_carries_reference_context() {
        let params = ReferenceParams::from_position(
            position_params(),
            ReferenceContext {
                include_declaration: true,
            },
        );
        assert!(params.context.include_declaration);
        assert_eq!(params.text_document_position_params, position_params());
    }

    #[test]
    fn test_from_position_carries_rename_new_name() {
        let params = RenameParams::from_position(position_params(), "renamed".to_owned());
        assert_eq!(params.new_name, "renamed");
    }

    #[test]
    fn test_from_position_signature_help_has_no_context() {
        let params = SignatureHelpParams::from_position(position_params(), ());
        assert!(params.context.is_none());
    }

    #[test]
    fn test_from_position_carries_completion_context() {
        let context = CompletionContext {
            trigger_kind: lsp_types::CompletionTriggerKind::TriggerCharacter,
            trigger_character: Some(".".to_owned()),
        };
        let params = CompletionParams::from_position(position_params(), Some(context));
        assert_eq!(
            params.context.and_then(|c| c.trigger_character).as_deref(),
            Some(".")
        );
    }

    #[test]
    fn test_request_timeout_is_per_params_type() {
        let client = LspClient::new(crate::config::LspServerConfig::rust_analyzer());
        assert_eq!(
            <CompletionParams as RequestTimeout>::timeout(&client),
            client.completion_timeout()
        );
        assert!(client.completion_timeout() < client.request_timeout());
        assert_eq!(
            <InlayHintParams as RequestTimeout>::timeout(&client),
            client.request_timeout()
        );
        assert_eq!(
            <SignatureHelpParams as RequestTimeout>::timeout(&client),
            client.request_timeout()
        );
        assert_eq!(
            <lsp_types::WorkspaceSymbolParams as RequestTimeout>::timeout(&client),
            client.request_timeout()
        );
        assert_eq!(
            <lsp_types::CodeAction as RequestTimeout>::timeout(&client),
            client.code_action_resolve_timeout()
        );
    }
}

/// Fake-server tests of the second request sent after project loading.
#[cfg(test)]
mod settled_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use std::{assert_matches, fs};

    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::io::BufReader;
    use tokio::sync::Mutex;
    use tokio::time::timeout;

    use super::super::testing::{checked_hierarchy_item, pos, translator_with_capabilities};
    use super::*;
    use crate::bridge::{
        COLD_WINDOW, IndexingPolicy, LocationContext, NewName, NotificationCache,
        apply_lifecycle_notification,
    };
    use crate::config::{IndexingReadyTimeoutSecs, ServerId, ToolKind};
    use crate::lsp::LspNotification;
    use crate::test_lsp::{
        FakeServer, client_path, next_framed_message, write_error_response, write_notification,
        write_response,
    };

    /// What the server does around one answer.
    #[derive(Clone, Copy)]
    struct Step {
        before: &'static [(&'static str, &'static str)],
        after: &'static [(&'static str, &'static str)],
        /// Number of locations, or of text edits, answered.
        size: usize,
        delay: Duration,
        reply: Reply,
    }

    /// The response a step sends.
    #[derive(Clone, Copy)]
    enum Reply {
        Items,
        Null,
        ContentModified,
    }

    const fn quiet(size: usize) -> Step {
        Step {
            before: &[],
            after: &[],
            size,
            delay: Duration::ZERO,
            reply: Reply::Items,
        }
    }

    const fn loading_until_after(size: usize) -> Step {
        Step {
            before: &[("a", "begin")],
            after: &[("a", "end")],
            size,
            delay: Duration::ZERO,
            reply: Reply::Items,
        }
    }

    const fn wrapped(size: usize) -> Step {
        Step {
            before: &[("a", "begin"), ("a", "end")],
            after: &[],
            size,
            delay: Duration::ZERO,
            reply: Reply::Items,
        }
    }

    /// Progress under the request's own work-done token, like pyright's.
    const fn wrapped_by_token(size: usize) -> Step {
        Step {
            before: &[("request", "begin"), ("request", "end")],
            after: &[],
            size,
            delay: Duration::ZERO,
            reply: Reply::Items,
        }
    }

    const fn left_open(token: &'static [(&'static str, &'static str)], size: usize) -> Step {
        Step {
            before: token,
            after: &[],
            size,
            delay: Duration::ZERO,
            reply: Reply::Items,
        }
    }

    const STUCK: &[(&str, &str)] = &[("stuck", "begin")];

    const LOAD_ON_OPEN: &[(&str, &str)] = &[("open", "begin"), ("open", "end")];

    /// A `("status", ...)` frame is a `serverStatus` report; any other is
    /// `$/progress` of that token.
    async fn progress(server: &mut FakeServer, frames: &[(&str, &str)]) {
        for (token, kind) in frames {
            if *token == "status" {
                write_notification(
                    &mut server.read_half_stdin,
                    "experimental/serverStatus",
                    json!({"quiescent": *kind == "ready"}),
                )
                .await;
                continue;
            }
            write_notification(
                &mut server.read_half_stdin,
                "$/progress",
                json!({"token": token, "value": {"kind": kind, "title": "Loading"}}),
            )
            .await;
        }
    }

    fn hierarchy_item_json(uri: &Value) -> Value {
        let range = json!({
            "start": {"line": 0, "character": 0},
            "end": {"line": 0, "character": 2},
        });
        json!({"name": "a", "kind": 12, "uri": uri, "range": range, "selectionRange": range})
    }

    fn answer(method: &str, uri: &Value, size: usize) -> Value {
        let range = json!({
            "start": {"line": 0, "character": 0},
            "end": {"line": 0, "character": 2},
        });
        if method == "textDocument/references" || method == "textDocument/definition" {
            Value::Array(vec![json!({"uri": uri, "range": range}); size])
        } else if method == "textDocument/hover" {
            json!({"contents": {"kind": "markdown", "value": "x".repeat(size)}})
        } else if method == "callHierarchy/incomingCalls" {
            let from = hierarchy_item_json(uri);
            Value::Array(vec![json!({"from": from, "fromRanges": [range]}); size])
        } else if method == "callHierarchy/outgoingCalls" {
            let to = hierarchy_item_json(uri);
            Value::Array(vec![json!({"to": to, "fromRanges": [range]}); size])
        } else if method.starts_with("typeHierarchy/") {
            Value::Array(vec![hierarchy_item_json(uri); size])
        } else {
            let edits = vec![json!({"range": range, "newText": "x"}); size];
            json!({"changes": {uri.as_str().unwrap(): edits}})
        }
    }

    /// Answers requests from `steps` in turn, repeating the last one, and
    /// counts them.
    fn serve(
        mut server: FakeServer,
        on_open: &'static [(&'static str, &'static str)],
        steps: Vec<Step>,
    ) -> Arc<AtomicUsize> {
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        tokio::spawn(async move {
            let mut pipe = std::mem::replace(&mut server.write_stdout, tokio::io::duplex(1).0);
            let mut wire = BufReader::new(&mut pipe);
            loop {
                let message = next_framed_message(&mut wire).await;
                let method = message["method"].as_str().unwrap().to_owned();
                if message.get("id").is_none() {
                    if method == "textDocument/didOpen" {
                        progress(&mut server, on_open).await;
                    }
                    continue;
                }
                let index = counter.fetch_add(1, Ordering::SeqCst);
                let step = steps[index.min(steps.len() - 1)];
                let params = &message["params"];
                let uri = params
                    .pointer("/textDocument/uri")
                    .unwrap_or_else(|| &params["item"]["uri"]);
                let own = params["workDoneToken"].as_str().unwrap_or_default();
                let own_token = |frames: &'static [(&'static str, &'static str)]| {
                    frames
                        .iter()
                        .map(|&(token, kind)| (if token == "request" { own } else { token }, kind))
                        .collect::<Vec<_>>()
                };
                progress(&mut server, &own_token(step.before)).await;
                tokio::time::sleep(step.delay).await;
                let writer = &mut server.read_half_stdin;
                match step.reply {
                    Reply::Items => {
                        let items = answer(&method, uri, step.size);
                        write_response(writer, &message["id"], items).await;
                    }
                    Reply::Null => write_response(writer, &message["id"], Value::Null).await,
                    Reply::ContentModified => {
                        write_error_response(writer, &message["id"], -32801, "content modified")
                            .await;
                    }
                }
                progress(&mut server, &own_token(step.after)).await;
            }
        });
        requests
    }

    fn caps() -> lsp_types::ServerCapabilities {
        lsp_types::ServerCapabilities {
            definition_provider: Some(lsp_types::DefinitionProvider::Bool(true)),
            hover_provider: Some(lsp_types::HoverProvider::Bool(true)),
            references_provider: Some(lsp_types::ReferencesProvider::Bool(true)),
            rename_provider: Some(lsp_types::RenameProvider::Bool(true)),
            call_hierarchy_provider: Some(lsp_types::CallHierarchyProvider::Bool(true)),
            type_hierarchy_provider: Some(lsp_types::TypeHierarchyProvider::Bool(true)),
            ..Default::default()
        }
    }

    struct Fixture {
        translator: Arc<Translator>,
        requests: Arc<AtomicUsize>,
        path: String,
        _dir: TempDir,
    }

    fn fixture(steps: Vec<Step>) -> Fixture {
        fixture_loading_on_open(&[], steps)
    }

    fn fixture_loading_on_open(
        on_open: &'static [(&'static str, &'static str)],
        steps: Vec<Step>,
    ) -> Fixture {
        let dir = TempDir::new().unwrap();
        let (translator, server) =
            translator_with_capabilities(&dir, &ServerId::from_static("rust"), caps());
        let path = dir.path().join("a.rs");
        fs::write(&path, "fn a() {}").unwrap();
        Fixture {
            translator: translator.reconfigured(|builder| {
                builder.with_indexing_ready_timeout(IndexingReadyTimeoutSecs::new(4).unwrap())
            }),
            requests: serve(server, on_open, steps),
            path: path.to_string_lossy().into_owned(),
            _dir: dir,
        }
    }

    impl Fixture {
        async fn references(&self) -> Result<usize> {
            let handled = self.translator.handle_references(
                client_path(self.path.clone()),
                pos(1, 4),
                true,
                LocationContext::None,
            );
            let result = timeout(Duration::from_secs(30), handled).await.unwrap()?;
            Ok(result.result.result.locations.len())
        }

        async fn definition(&self) -> Result<usize> {
            let handled = self.translator.handle_definition(
                client_path(self.path.clone()),
                pos(1, 4),
                LocationContext::None,
            );
            let result = timeout(Duration::from_secs(30), handled).await.unwrap()?;
            Ok(result.locations.len())
        }

        async fn hover(&self) -> Result<String> {
            let handled = self
                .translator
                .handle_hover(client_path(self.path.clone()), pos(1, 4));
            let result = timeout(Duration::from_secs(30), handled).await.unwrap()?;
            Ok(result.contents)
        }

        /// The references found and whether the result was flagged.
        async fn flagged_references(&self) -> (usize, bool) {
            let handled = self.translator.handle_references(
                client_path(self.path.clone()),
                pos(1, 4),
                true,
                LocationContext::None,
            );
            let result = timeout(Duration::from_secs(30), handled)
                .await
                .unwrap()
                .unwrap();
            (
                result.result.result.locations.len(),
                result.indexing.indexing_in_progress,
            )
        }

        async fn rename(&self) -> Result<usize> {
            let handled = self.translator.handle_rename(
                client_path(self.path.clone()),
                pos(1, 4),
                NewName::try_from("b".to_owned()).unwrap(),
            );
            let result = timeout(Duration::from_secs(30), handled).await.unwrap()?;
            Ok(serde_json::to_value(result).unwrap()["changes"][0]["edits"]
                .as_array()
                .map_or(0, Vec::len))
        }

        fn item(&self) -> CheckedHierarchyItem {
            let uri = url::Url::from_file_path(&self.path).unwrap();
            checked_hierarchy_item(json!({
                "name": "a",
                "kind": 12,
                "uri": uri.as_str(),
                "range": {"start": {"line": 1, "character": 1}, "end": {"line": 1, "character": 3}},
                "selectionRange":
                    {"start": {"line": 1, "character": 1}, "end": {"line": 1, "character": 3}},
            }))
        }

        fn requests(&self) -> usize {
            self.requests.load(Ordering::SeqCst)
        }
    }

    /// #1151: typescript-language-server begins to load on `didOpen` and
    /// answers the request before it has read the project.
    #[tokio::test]
    async fn a_definition_answered_during_a_load_begun_on_open_is_asked_again() {
        let first = Step {
            after: &[("open", "end")],
            ..quiet(1)
        };
        let fixture = fixture_loading_on_open(&[("open", "begin")], vec![first, quiet(2)]);

        assert_eq!(fixture.definition().await.unwrap(), 2);
        assert_eq!(fixture.requests(), 2);
    }

    #[tokio::test]
    async fn a_definition_during_a_load_outlasting_the_wait_is_an_error() {
        let fixture = fixture_loading_on_open(STUCK, vec![quiet(1)]);

        assert_matches!(
            fixture.definition().await,
            Err(Error::WorkspaceIndexing { .. })
        );
    }

    #[tokio::test]
    async fn a_hover_answered_during_a_load_begun_on_open_is_asked_again() {
        let first = Step {
            after: &[("open", "end")],
            ..quiet(1)
        };
        let fixture = fixture_loading_on_open(&[("open", "begin")], vec![first, quiet(2)]);

        assert_eq!(fixture.hover().await.unwrap(), "xx");
        assert_eq!(fixture.requests(), 2);
    }

    #[tokio::test]
    async fn an_answer_overlapped_by_loading_is_asked_for_again() {
        let fixture = fixture(vec![loading_until_after(1), quiet(2)]);

        assert_eq!(fixture.references().await.unwrap(), 2);
        assert_eq!(fixture.requests(), 2);
    }

    #[tokio::test]
    async fn a_server_wrapping_every_request_in_progress_is_asked_twice_and_succeeds() {
        let fixture = fixture(vec![wrapped(1)]);

        assert_eq!(fixture.references().await.unwrap(), 1);
        assert_eq!(fixture.rename().await.unwrap(), 1);
        assert_eq!(fixture.references().await.unwrap(), 1);
        assert_eq!(fixture.requests(), 6);
    }

    /// #1023: progress under the token mcpls put on the request is not a load,
    /// so no call is sent twice and the load window never begins.
    #[tokio::test]
    async fn progress_under_the_request_token_is_neither_a_load_nor_a_resend() {
        let fixture = fixture(vec![wrapped_by_token(1)]);
        let client = window_client(&fixture);
        let mark = client.load_window().mark();

        assert_eq!(fixture.references().await.unwrap(), 1);
        assert_eq!(fixture.rename().await.unwrap(), 1);
        assert_eq!(fixture.references().await.unwrap(), 1);

        assert_eq!(fixture.requests(), 3);
        assert!(!client.load_window().began_since(mark));
    }

    #[tokio::test]
    async fn a_load_that_began_and_ended_after_the_did_open_is_not_missed() {
        let fixture = fixture_loading_on_open(LOAD_ON_OPEN, vec![quiet(1), quiet(2)]);
        let call = fixture
            .translator
            .position_call::<lsp_types::ReferencesRequest>(
                &client_path(fixture.path.clone()),
                pos(1, 4),
                IndexingGate::Required(Capability::References),
                ReferenceContext {
                    include_declaration: true,
                },
            )
            .await
            .unwrap();
        let PositionedCall { doc, params, .. } = call;
        // The load is over before the request is sent.
        timeout(Duration::from_secs(10), async {
            while doc.client().load_window().mark() == doc.progress_mark() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let locations = fixture
            .translator
            .settled_request::<lsp_types::ReferencesRequest>(
                &doc,
                params,
                tokio::time::Instant::now(),
            )
            .await
            .unwrap();

        assert_eq!(locations.result.map_or(0, |found| found.len()), 2);
        assert_eq!(fixture.requests(), 2);
    }

    #[tokio::test]
    async fn a_retried_rename_fails_while_an_earlier_load_is_still_running() {
        let fixture = fixture(vec![left_open(STUCK, 1), quiet(1)]);
        let first = fixture.rename().await.unwrap_err();
        assert_matches!(first, Error::WorkspaceIndexing { .. });

        let retried = fixture.rename().await.unwrap_err();

        assert_matches!(retried, Error::WorkspaceIndexing { .. });
    }

    #[tokio::test]
    async fn a_slow_rename_whose_load_already_ended_is_asked_for_again() {
        let slow = Step {
            delay: Duration::from_millis(4500),
            ..wrapped(1)
        };
        let fixture = fixture(vec![slow, quiet(2)]);

        assert_eq!(fixture.rename().await.unwrap(), 2);
    }

    #[tokio::test]
    async fn hierarchy_walks_overlapped_by_loading_are_asked_for_again() {
        let calls = fixture(vec![loading_until_after(1), quiet(2)]);
        let incoming = calls.translator.handle_incoming_calls(calls.item()).await;
        assert_eq!(incoming.unwrap().result.calls.len(), 2);
        assert_eq!(calls.requests(), 2);

        let types = fixture(vec![loading_until_after(1), quiet(2)]);
        let supertypes = types.translator.handle_supertypes(types.item()).await;
        assert_eq!(supertypes.unwrap().result.items.len(), 2);
        assert_eq!(types.requests(), 2);
    }

    #[tokio::test]
    async fn the_indexing_gate_and_the_wait_for_a_load_share_one_timeout() {
        let mut cache = NotificationCache::new();
        let server = ServerId::from_static("rust");
        for kind in ["begin", "end"] {
            let params = serde_json::from_value(
                json!({"token": "gate", "value": {"kind": kind, "title": "Loading"}}),
            )
            .unwrap();
            apply_lifecycle_notification(&mut cache, &server, LspNotification::Progress(params));
        }
        let mut fixture = fixture(vec![left_open(STUCK, 1)]);
        fixture.translator = fixture
            .translator
            .reconfigured(|builder| builder.with_notification_cache(Arc::new(Mutex::new(cache))));
        let started = Instant::now();

        assert_eq!(fixture.references().await.unwrap(), 1);

        // The gate holds for the settle period (3 s) of the 4 s bound.
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_secs(3), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(6), "{elapsed:?}");
    }

    const fn replying(reply: Reply) -> Step {
        Step { reply, ..quiet(0) }
    }

    /// The sequence rust-analyzer sent on Windows: a full answer overlapped by
    /// loading, then "content modified", then `null` on the client's retry.
    #[tokio::test]
    async fn a_null_resend_does_not_replace_the_references_already_received() {
        let fixture = fixture(vec![
            wrapped(2),
            replying(Reply::ContentModified),
            replying(Reply::Null),
        ]);

        assert_eq!(fixture.references().await.unwrap(), 2);
        assert_eq!(fixture.requests(), 3);
    }

    #[tokio::test]
    async fn an_empty_resend_does_not_replace_a_non_empty_answer() {
        let references = fixture(vec![wrapped(2), quiet(0)]);
        assert_eq!(references.references().await.unwrap(), 2);

        let calls = fixture(vec![wrapped(2), replying(Reply::Null)]);
        let incoming = calls.translator.handle_incoming_calls(calls.item()).await;
        assert_eq!(incoming.unwrap().result.calls.len(), 2);

        let types = fixture(vec![wrapped(2), quiet(0)]);
        let supertypes = types.translator.handle_supertypes(types.item()).await;
        assert_eq!(supertypes.unwrap().result.items.len(), 2);
    }

    #[tokio::test]
    async fn rename_fails_retryably_when_the_resend_loses_every_edit() {
        let fixture = fixture(vec![wrapped(1), replying(Reply::Null)]);

        let error = fixture.rename().await.unwrap_err();

        assert_matches!(error, Error::WorkspaceIndexing { .. });
    }

    #[tokio::test]
    async fn a_silent_server_is_asked_once() {
        let fixture = fixture(vec![quiet(1)]);

        assert_eq!(fixture.rename().await.unwrap(), 1);
        assert_eq!(fixture.requests(), 1);
    }

    #[tokio::test]
    async fn rename_fails_when_the_second_answer_is_still_overlapped() {
        let fixture = fixture(vec![wrapped(1), left_open(STUCK, 1)]);

        let error = fixture.rename().await.unwrap_err();

        assert_matches!(error, Error::WorkspaceIndexing { .. });
        assert_eq!(fixture.requests(), 2);
    }

    #[tokio::test]
    async fn references_return_the_second_answer_when_it_is_still_overlapped() {
        let fixture = fixture(vec![wrapped(1), left_open(STUCK, 2)]);

        assert_eq!(fixture.references().await.unwrap(), 2);
    }

    #[tokio::test]
    async fn a_load_outlasting_the_wait_keeps_the_first_references_and_fails_rename() {
        let fixture = fixture(vec![left_open(STUCK, 1)]);

        assert_eq!(fixture.references().await.unwrap(), 1);
        assert_eq!(fixture.requests(), 1);

        let fixture = self::fixture(vec![left_open(STUCK, 1)]);
        let error = fixture.rename().await.unwrap_err();
        assert_matches!(error, Error::WorkspaceIndexing { .. });
        assert_eq!(fixture.requests(), 1);
    }

    const READY: &[(&str, &str)] = &[("status", "ready")];
    const BUSY: &[(&str, &str)] = &[("status", "busy")];

    #[tokio::test]
    async fn progress_of_a_server_status_server_does_not_count() {
        let fixture = fixture_loading_on_open(READY, vec![wrapped(1)]);

        assert_eq!(fixture.references().await.unwrap(), 1);
        assert_eq!(fixture.requests(), 1);
    }

    #[tokio::test]
    async fn a_loading_status_fails_rename_and_flags_references() {
        let fixture = fixture_loading_on_open(BUSY, vec![quiet(1)]);

        let (found, flagged) = fixture.flagged_references().await;
        assert_eq!(found, 1);
        assert!(flagged);
        assert_matches!(
            fixture.rename().await.unwrap_err(),
            Error::WorkspaceIndexing { .. }
        );
    }

    /// The reader-side entry the message loop feeds, on the connection that
    /// carries the requests.
    fn window_client(fixture: &Fixture) -> LspClient {
        fixture
            .translator
            .client_for_file(std::path::Path::new(&fixture.path), ToolKind::References)
            .unwrap()
            .1
    }

    fn observe_progress(client: &LspClient, kind: &str) {
        client
            .load_window()
            .observe(&LspNotification::Progress(lsp_types::ProgressParams {
                token: lsp_types::ProgressToken::Int(7),
                value: json!({"kind": kind}),
            }));
    }

    /// Reports every `every` seconds until `until` seconds after now.
    fn report_in_background(client: LspClient, every: u64, until: u64) {
        tokio::spawn(async move {
            for _ in 0..until / every {
                tokio::time::sleep(Duration::from_secs(every)).await;
                observe_progress(&client, "report");
            }
        });
    }

    async fn at_second(started: tokio::time::Instant, second: u64) {
        tokio::time::sleep_until(started + Duration::from_secs(second)).await;
    }

    /// #1018 (a) and (b): a load that keeps reporting is still running past
    /// 60 s for rename and the flag, not for the wait; once silent it ends.
    #[tokio::test(start_paused = true)]
    async fn a_reporting_load_blocks_rename_and_flags_references_until_it_is_silent() {
        let fixture = fixture(vec![quiet(1)]);
        let client = window_client(&fixture);
        let started = tokio::time::Instant::now();
        observe_progress(&client, "begin");
        report_in_background(client, 2, 100);

        at_second(started, 90).await;
        let asked = tokio::time::Instant::now();
        let (_, flagged) = fixture.flagged_references().await;
        assert!(flagged);
        assert!(asked.elapsed() < Duration::from_secs(1));
        assert_matches!(
            fixture.rename().await.unwrap_err(),
            Error::WorkspaceIndexing { .. }
        );
        assert!(asked.elapsed() >= Duration::from_secs(4));

        at_second(started, 161).await;
        assert_eq!(fixture.rename().await.unwrap(), 1);
        assert!(!fixture.flagged_references().await.1);
    }

    /// #1018 (c): progress keeps a loading status alive past 60 s.
    #[tokio::test(start_paused = true)]
    async fn progress_keeps_a_loading_status_open_without_delaying_references() {
        let fixture = fixture(vec![quiet(1)]);
        let client = window_client(&fixture);
        let started = tokio::time::Instant::now();
        client.load_window().observe(&LspNotification::Other {
            method: "experimental/serverStatus".into(),
            params: Some(json!({"quiescent": false})),
        });
        report_in_background(client, 5, 120);

        at_second(started, 90).await;
        let asked = tokio::time::Instant::now();
        assert!(fixture.flagged_references().await.1);
        assert!(asked.elapsed() < Duration::from_secs(1));
        assert_matches!(
            fixture.rename().await.unwrap_err(),
            Error::WorkspaceIndexing { .. }
        );
    }

    fn cold_fixture(timeout_seconds: u64) -> Fixture {
        let mut fixture = fixture(vec![quiet(1)]);
        fixture.translator = fixture.translator.reconfigured(|builder| {
            builder
                .with_cold_window(COLD_WINDOW)
                .with_indexing_ready_timeout(
                    IndexingReadyTimeoutSecs::new(timeout_seconds).unwrap(),
                )
        });
        fixture
    }

    /// #1016: without an anchor the whole window is waited from the call.
    #[tokio::test(start_paused = true)]
    async fn a_settled_request_waits_out_the_default_cold_window() {
        let fixture = cold_fixture(30);
        let asked = tokio::time::Instant::now();

        let (_, flagged) = fixture.flagged_references().await;

        assert!(!flagged);
        assert!(asked.elapsed() >= COLD_WINDOW);
        assert_eq!(fixture.requests(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn the_cold_window_runs_from_initialized() {
        let fixture = cold_fixture(30);
        window_client(&fixture).load_window().mark_initialized();
        tokio::time::advance(COLD_WINDOW).await;
        let asked = tokio::time::Instant::now();

        assert_eq!(fixture.rename().await.unwrap(), 1);

        assert!(asked.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_quiescent_server_skips_the_cold_window() {
        let fixture = cold_fixture(30);
        window_client(&fixture)
            .load_window()
            .observe(&LspNotification::Other {
                method: "experimental/serverStatus".into(),
                params: Some(json!({"quiescent": true})),
            });
        let asked = tokio::time::Instant::now();

        assert_eq!(fixture.rename().await.unwrap(), 1);

        assert!(asked.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_deadline_inside_the_cold_window_fails_rename_and_flags_references() {
        let mut fixture = cold_fixture(4);
        fixture.translator = fixture
            .translator
            .reconfigured(|builder| builder.with_cold_window(Duration::from_mins(1)));

        assert_matches!(
            fixture.rename().await.unwrap_err(),
            Error::WorkspaceIndexing { .. }
        );
        assert_eq!(fixture.requests(), 0);
        assert!(fixture.flagged_references().await.1);
        assert_eq!(fixture.requests(), 1);
    }

    /// #1016/#1017: a disabled indexing policy skips every wait.
    #[tokio::test(start_paused = true)]
    async fn a_disabled_policy_skips_the_cold_window() {
        let mut cache = NotificationCache::new();
        cache.set_indexing_policy(ServerId::from_static("rust"), IndexingPolicy::Disabled);
        let mut fixture = cold_fixture(30);
        fixture.translator = fixture
            .translator
            .reconfigured(|builder| builder.with_notification_cache(Arc::new(Mutex::new(cache))));
        let asked = tokio::time::Instant::now();

        assert_eq!(fixture.rename().await.unwrap(), 1);

        assert!(asked.elapsed() < Duration::from_secs(1));
    }

    /// A server that wraps each request in its own progress pair, like pyright's
    /// "Finding references", answers from a loaded project: the tracker still
    /// reads loading for a moment afterwards, which must not flag the result.
    #[tokio::test(start_paused = true)]
    async fn per_request_progress_does_not_flag_references() {
        let id = ServerId::from_static("rust");
        let cache = Arc::new(Mutex::new(NotificationCache::new()));
        let mut fixture = fixture(vec![Step {
            delay: Duration::from_millis(50),
            ..wrapped(1)
        }]);
        fixture.translator = fixture
            .translator
            .reconfigured(|builder| builder.with_notification_cache(Arc::clone(&cache)));

        for call in 0..5 {
            // The pump applies the pair while the request is in flight.
            let pump = async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                for kind in ["begin", "end"] {
                    let params = lsp_types::ProgressParams {
                        token: lsp_types::ProgressToken::Int(1),
                        value: json!({"kind": kind}),
                    };
                    apply_lifecycle_notification(
                        &mut *cache.lock().await,
                        &id,
                        LspNotification::Progress(params),
                    );
                }
            };

            let ((_, flagged), ()) = tokio::join!(fixture.flagged_references(), pump);

            assert!(!flagged, "call {call}");
            tokio::time::advance(Duration::from_millis(100)).await;
        }
    }

    /// A server that rejects while it is loading is asked again once idle.
    #[tokio::test(start_paused = true)]
    async fn a_rejection_during_a_load_is_resent_once_the_load_ends() {
        let fixture = fixture(vec![replying(Reply::ContentModified), quiet(1)]);
        let client = window_client(&fixture);
        client.load_window().observe(&status_notification(false));
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            client.load_window().observe(&status_notification(true));
        });

        assert_eq!(fixture.rename().await.unwrap(), 1);
        assert_eq!(fixture.requests(), 2);
    }

    /// Still loading at the deadline is the retryable error; without a load the
    /// server's own rejection reaches the caller.
    #[tokio::test(start_paused = true)]
    async fn a_rejection_is_retryable_only_while_the_server_loads() {
        let loading = fixture(vec![replying(Reply::ContentModified)]);
        window_client(&loading)
            .load_window()
            .observe(&status_notification(false));
        assert_matches!(
            loading.rename().await.unwrap_err(),
            Error::WorkspaceIndexing { .. }
        );
        assert_eq!(loading.requests(), 1);

        let idle = fixture(vec![replying(Reply::ContentModified)]);
        assert_matches!(idle.rename().await.unwrap_err(), Error::LspServerError(_));
        assert_eq!(idle.requests(), 1);
    }

    /// A load begun over 60 s ago that still reports makes a rejection
    /// retryable for references, which wait on the begin-anchored basis.
    #[tokio::test(start_paused = true)]
    async fn a_rejection_during_a_long_reporting_load_is_retryable_for_references() {
        let fixture = fixture(vec![replying(Reply::ContentModified)]);
        let client = window_client(&fixture);
        let started = tokio::time::Instant::now();
        observe_progress(&client, "begin");
        report_in_background(client, 2, 120);
        at_second(started, 90).await;

        let error = fixture.references().await.unwrap_err();

        assert_matches!(error, Error::WorkspaceIndexing { .. });
    }

    fn status_notification(quiescent: bool) -> LspNotification {
        LspNotification::Other {
            method: "experimental/serverStatus".into(),
            params: Some(json!({"quiescent": quiescent})),
        }
    }

    /// #1019: every hierarchy walk carries the flag of an unsettled answer.
    #[tokio::test(start_paused = true)]
    async fn every_hierarchy_walk_flags_an_unsettled_answer() {
        let fixture = fixture_loading_on_open(BUSY, vec![quiet(1)]);
        let translator = &fixture.translator;

        let incoming = translator.handle_incoming_calls(fixture.item()).await;
        let outgoing = translator.handle_outgoing_calls(fixture.item()).await;
        let supertypes = translator.handle_supertypes(fixture.item()).await;
        let subtypes = translator.handle_subtypes(fixture.item()).await;

        assert!(incoming.unwrap().indexing.indexing_in_progress);
        assert!(outgoing.unwrap().indexing.indexing_in_progress);
        assert!(supertypes.unwrap().indexing.indexing_in_progress);
        assert!(subtypes.unwrap().indexing.indexing_in_progress);
    }

    /// #1016: the translator a server runs with holds requests back by default.
    #[test]
    fn the_cold_window_is_on_by_default() {
        assert_eq!(
            Translator::builder().build().cold_window,
            Duration::from_secs(2)
        );
    }
}
