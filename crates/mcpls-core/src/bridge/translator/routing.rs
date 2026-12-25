//! Client/server routing, document-open preparation, and capability gating
//! shared by every LSP-round-trip tool-call handler.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::Translator;
use super::positioned::DisclosedDocument;
use super::respawn::BackoffPolicy;
use super::servers::{IdleState, RouteLease};
use super::watching::Refreshed;
use crate::bridge::resources::{DiagnosticsResourceUri, parse_uri};
use crate::bridge::state::Forget;
use crate::bridge::{
    Access, ClientPath, InFlightGuard, LinePresence, OpenRequest, Position, WorkspacePath,
};
use crate::config::{
    FileKey, LanguageId, NoServerReason, RouteTable, ServerId, ToolKind, ToolRouter,
    base_language_id,
};
use crate::error::{
    BackgroundTask, EchoedUri, Error, ErrorChain, Result, ServerSpawnFailure, StartupFailure,
};
use crate::lsp::{LspClient, ProgressMark};
use crate::spelling::spelled_enum;
use crate::util::{lock_std, on_blocking_pool};

/// Total time `Translator::flush_pending_closes` may spend per call.
const FLUSH_PENDING_CLOSES_DEADLINE: std::time::Duration = std::time::Duration::from_secs(1);

/// Most tracked paths one [`Translator::prune_vanished_documents`] call stats.
/// Up to this many tracked documents, every call checks all of them.
const MAX_VANISH_STATS_PER_CALL: usize = 1024;

/// Most vanished paths awaiting their `resources/updated` announcement.
const MAX_VANISHED_QUEUE: usize = 256;

/// Appends `paths` to the announcement queue, without duplicates and dropping
/// the oldest past [`MAX_VANISHED_QUEUE`].
fn queue_vanished(queue: &mut VecDeque<PathBuf>, paths: &[PathBuf]) {
    for path in paths {
        if !queue.contains(path) {
            queue.push_back(path.clone());
        }
    }
    let excess = queue.len().saturating_sub(MAX_VANISHED_QUEUE);
    if excess > 0 {
        tracing::debug!(excess, "dropping the oldest unannounced vanished files");
        queue.drain(..excess);
    }
}

/// The paths among `candidates` that no longer exist. Blocks on one stat per
/// path, so it runs on the blocking pool.
fn missing_paths(candidates: Vec<PathBuf>) -> Vec<PathBuf> {
    candidates
        .into_iter()
        .filter(|path| {
            std::fs::symlink_metadata(path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        })
        .collect()
}

/// A document opened for a handler's LSP round-trip, together with the
/// routed server and client.
///
/// Owns an [`InFlightGuard`], so the document cannot be evicted by the
/// document tracker's LRU while this value is alive (#503). Fields are
/// reachable only through borrowing accessors, so a handler must keep the
/// whole `PreparedDocument` bound until its request completes -- destructuring
/// it would drop the guard early.
#[derive(Debug)]
#[must_use = "dropping a PreparedDocument makes its document evictable mid-request"]
pub(super) struct PreparedDocument {
    server_id: ServerId,
    client: LspClient,
    uri: lsp_types::Uri,
    path: PathBuf,
    progress_mark: ProgressMark,
    _in_flight: InFlightGuard,
    /// Keeps the server from being stopped for idleness while the document
    /// is used; `None` for a background resync.
    _lease: Option<RouteLease>,
}

impl PreparedDocument {
    pub(super) const fn server_id(&self) -> &ServerId {
        &self.server_id
    }

    pub(super) const fn client(&self) -> &LspClient {
        &self.client
    }

    pub(super) const fn uri(&self) -> &lsp_types::Uri {
        &self.uri
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// The point in the connection's `$/progress` frames before this
    /// document was synced, so a load its `didOpen` triggers comes after it.
    pub(super) const fn progress_mark(&self) -> ProgressMark {
        self.progress_mark
    }
}

/// A request's route: the server, its client, the lease that holds it and the
/// validated file.
#[derive(Debug)]
struct Routed {
    server_id: ServerId,
    client: LspClient,
    lease: RouteLease,
    path: WorkspacePath,
}

/// Whether opening a document waits for the routed server to finish indexing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IndexingWait {
    Wait,
    Skip,
}

/// The capability a [`Translator::prepare_gated_document`] call site gates
/// on, together with whether it also applies
/// [`Translator::wait_for_indexing_ready`], declared explicitly at the same
/// place capability-gating is declared so a newly added (or newly gated) tool
/// can't silently ship without an indexing-readiness decision either way.
///
/// Only a [`FileLocalCapability`] fits [`Self::FileLocal`], so a
/// name-resolving tool cannot skip the indexing wait by accident.
///
/// This only covers call sites that actually go through
/// `prepare_gated_document`. The disclosed tools open through
/// `prepare_disclosed_document`, which takes a [`DisclosedCapability`] and
/// answers with an `Indexed` result, and `require_routed_capability` only
/// checks a capability without opening anything. Two further production
/// handlers bypass the chokepoint entirely and so make no `IndexingGate`
/// decision at all:
/// - `handle_workspace_symbol` (`workspace_symbol_search`) has no per-file
///   document to resolve or open (it resolves via `resolve_any` instead), so
///   it cannot be routed through this chokepoint as-is. It only waits for a
///   freshly started server to enumerate its files; gating it on indexing
///   readiness stays a deliberate limitation (spec FR-008, #423).
/// - `handle_diagnostics` calls the ungated `Translator::prepare_document`
///   sibling directly, so it gets neither an indexing-readiness decision nor
///   a capability check. The indexing-readiness half of that is deliberate,
///   not an oversight (#445): unlike `handle_incoming_calls`/`handle_outgoing_calls`
///   (#423), it reads from the notification-cache poll path rather than
///   issuing a live whole-workspace LSP request, so blocking it on
///   `wait_for_indexing_ready` the way `Required` does for the other
///   handlers would be the wrong fix shape (it would stall a cache read on a
///   signal the cache itself doesn't need). Instead, the `get_diagnostics`
///   MCP tool (`mcp::server::get_diagnostics`) independently resolves the
///   file's diagnostics-route server and reports its indexing state as an
///   explicit `indexing_in_progress` flag on the response
///   (`mcp::server::DiagnosticsResponse`), so a mid-index pull (which can
///   read as "no errors" while rust-analyzer is still loading) is flagged
///   rather than silently trusted. The missing capability check was not
///   analyzed as part of #445 and remains an open question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IndexingGate {
    /// This tool's answer depends on whole-workspace analysis (e.g. hover,
    /// definition, references, rename, completions, code actions, call
    /// hierarchy incoming/outgoing calls): wait for indexing before opening.
    Required(Capability),
    /// This tool's answer is file-local, so it is valid mid-index and carries
    /// no signal: document symbols (also used by name addressing and
    /// `enclosing_symbol`), folding ranges, selection ranges, document
    /// highlights, format document and format range.
    ///
    /// Name-resolving tools that must not stall a cold start (signature help,
    /// inlay hints, prepare call/type hierarchy; the #423 scope decision) do
    /// not fit here: they open through `Translator::prepare_disclosed_document`, whose
    /// `DisclosedDocument` can only answer with an `Indexed` result carrying
    /// `indexing_in_progress` (#668).
    FileLocal(FileLocalCapability),
}

impl IndexingGate {
    /// The capability the call site gates on.
    pub(super) fn capability(self) -> Capability {
        match self {
            Self::Required(capability) => capability,
            Self::FileLocal(capability) => capability.into(),
        }
    }
}

/// The capabilities whose answer is file-local and so valid mid-index; the
/// only ones [`IndexingGate::FileLocal`] accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FileLocalCapability {
    /// [`Capability::DocumentSymbols`].
    DocumentSymbols,
    /// [`Capability::FoldingRange`].
    FoldingRange,
    /// [`Capability::SelectionRange`].
    SelectionRange,
    /// [`Capability::DocumentHighlights`].
    DocumentHighlights,
    /// [`Capability::FormatDocument`].
    FormatDocument,
    /// [`Capability::FormatRange`].
    FormatRange,
}

impl From<FileLocalCapability> for Capability {
    fn from(capability: FileLocalCapability) -> Self {
        match capability {
            FileLocalCapability::DocumentSymbols => Self::DocumentSymbols,
            FileLocalCapability::FoldingRange => Self::FoldingRange,
            FileLocalCapability::SelectionRange => Self::SelectionRange,
            FileLocalCapability::DocumentHighlights => Self::DocumentHighlights,
            FileLocalCapability::FormatDocument => Self::FormatDocument,
            FileLocalCapability::FormatRange => Self::FormatRange,
        }
    }
}

/// The capabilities of the name-resolving tools that must not stall a cold
/// start: they open through [`Translator::prepare_disclosed_document`], which
/// never waits for indexing, so only these four can reach it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DisclosedCapability {
    /// [`Capability::SignatureHelp`].
    SignatureHelp,
    /// [`Capability::InlayHints`].
    InlayHints,
    /// [`Capability::CallHierarchy`].
    CallHierarchy,
    /// [`Capability::TypeHierarchy`].
    TypeHierarchy,
}

impl From<DisclosedCapability> for Capability {
    fn from(capability: DisclosedCapability) -> Self {
        match capability {
            DisclosedCapability::SignatureHelp => Self::SignatureHelp,
            DisclosedCapability::InlayHints => Self::InlayHints,
            DisclosedCapability::CallHierarchy => Self::CallHierarchy,
            DisclosedCapability::TypeHierarchy => Self::TypeHierarchy,
        }
    }
}

spelled_enum! {
    /// An LSP server capability mcpls gates a tool on before dispatching its request.
    ///
    /// Ties the [`ServerCapabilities`](lsp_types::ServerCapabilities) field name
    /// (used only for the error message, through `Display`) to the predicate that
    /// actually checks it, so the two cannot drift apart the way two independent,
    /// hand-picked call-site values could.
    Capability {
        /// `completionProvider` (`textDocument/completion`).
        Completions => "completionProvider",
        /// `signatureHelpProvider` (`textDocument/signatureHelp`).
        SignatureHelp => "signatureHelpProvider",
        /// `inlayHintProvider` (`textDocument/inlayHint`).
        InlayHints => "inlayHintProvider",
        /// `hoverProvider` (`textDocument/hover`).
        Hover => "hoverProvider",
        /// `definitionProvider` (`textDocument/definition`).
        Definition => "definitionProvider",
        /// `referencesProvider` (`textDocument/references`).
        References => "referencesProvider",
        /// `implementationProvider` (`textDocument/implementation`).
        Implementation => "implementationProvider",
        /// `typeDefinitionProvider` (`textDocument/typeDefinition`).
        TypeDefinition => "typeDefinitionProvider",
        /// `callHierarchyProvider` (`textDocument/prepareCallHierarchy`,
        /// `callHierarchy/incomingCalls`, `callHierarchy/outgoingCalls`).
        CallHierarchy => "callHierarchyProvider",
        /// `renameProvider` (`textDocument/rename`).
        Rename => "renameProvider",
        /// `documentFormattingProvider` (`textDocument/formatting`).
        FormatDocument => "documentFormattingProvider",
        /// `codeActionProvider` (`textDocument/codeAction`).
        CodeActions => "codeActionProvider",
        /// `documentSymbolProvider` (`textDocument/documentSymbol`).
        DocumentSymbols => "documentSymbolProvider",
        /// `workspaceSymbolProvider` (`workspace/symbol`).
        WorkspaceSymbols => "workspaceSymbolProvider",
        /// `declarationProvider` (`textDocument/declaration`).
        Declaration => "declarationProvider",
        /// `typeHierarchyProvider` (`textDocument/prepareTypeHierarchy`,
        /// `typeHierarchy/supertypes`, `typeHierarchy/subtypes`).
        TypeHierarchy => "typeHierarchyProvider",
        /// `renameProvider.prepareProvider` (`textDocument/prepareRename`). Gated
        /// on the [`ToolKind::Rename`] route, so it is never the primary
        /// capability of its tool.
        PrepareRename => "renameProvider.prepareProvider",
        /// `documentHighlightProvider` (`textDocument/documentHighlight`).
        DocumentHighlights => "documentHighlightProvider",
        /// `documentRangeFormattingProvider` (`textDocument/rangeFormatting`).
        FormatRange => "documentRangeFormattingProvider",
        /// `selectionRangeProvider` (`textDocument/selectionRange`).
        SelectionRange => "selectionRangeProvider",
        /// `foldingRangeProvider` (`textDocument/foldingRange`).
        FoldingRange => "foldingRangeProvider",
        /// `workspace.fileOperations.willRename` (`workspace/willRenameFiles`).
        /// Gated on the [`ToolKind::Rename`] route, so it is never the primary
        /// capability of its tool.
        WillRenameFiles => "workspace.fileOperations.willRename",
    }
}

const _: () = assert!(Capability::ALL.len() <= u32::BITS as usize);

impl Capability {
    /// The [`ToolKind`] whose route this capability gates -- the single
    /// source tying a gated handler's routing to its capability check.
    pub(crate) const fn tool_kind(self) -> ToolKind {
        match self {
            Self::Completions => ToolKind::Completions,
            Self::SignatureHelp => ToolKind::SignatureHelp,
            Self::InlayHints => ToolKind::InlayHints,
            Self::Hover => ToolKind::Hover,
            Self::Definition => ToolKind::Definition,
            Self::References => ToolKind::References,
            Self::Implementation => ToolKind::Implementation,
            Self::TypeDefinition => ToolKind::TypeDefinition,
            Self::CallHierarchy => ToolKind::CallHierarchy,
            Self::Rename | Self::PrepareRename | Self::WillRenameFiles => ToolKind::Rename,
            Self::FormatDocument => ToolKind::FormatDocument,
            Self::CodeActions => ToolKind::CodeActions,
            Self::DocumentSymbols => ToolKind::DocumentSymbols,
            Self::WorkspaceSymbols => ToolKind::WorkspaceSymbols,
            Self::Declaration => ToolKind::Declaration,
            Self::TypeHierarchy => ToolKind::TypeHierarchy,
            Self::DocumentHighlights => ToolKind::DocumentHighlights,
            Self::FormatRange => ToolKind::FormatRange,
            Self::SelectionRange => ToolKind::SelectionRange,
            Self::FoldingRange => ToolKind::FoldingRange,
        }
    }

    /// Whether this is the capability [`Self::for_tool`] returns for its
    /// [`ToolKind`]. [`Self::PrepareRename`] and [`Self::WillRenameFiles`] are
    /// not: they share the `Rename` route, and `Rename` precedes them in
    /// [`Self::ALL`].
    pub(crate) const fn is_primary(self) -> bool {
        !matches!(self, Self::PrepareRename | Self::WillRenameFiles)
    }

    /// The primary capability gating `tool` (the first match in
    /// [`Self::ALL`]), or `None` for a tool dispatched without a capability
    /// check (`Diagnostics`). Derived from [`Self::tool_kind`] over
    /// [`Self::ALL`], so the pairing has a single source.
    pub(crate) const fn for_tool(tool: ToolKind) -> Option<Self> {
        Self::find_gating(&Self::ALL, tool)
    }

    const fn find_gating(candidates: &[Self], tool: ToolKind) -> Option<Self> {
        match candidates {
            // `PartialEq` is not const, so compare discriminants.
            [first, rest @ ..] => {
                if first.is_primary() && first.tool_kind() as u8 == tool as u8 {
                    Some(*first)
                } else {
                    Self::find_gating(rest, tool)
                }
            }
            [] => None,
        }
    }

    /// Whether the answer depends on files other than the one addressed, so
    /// it can be partial while the server is still loading the project.
    pub(crate) const fn is_cross_file(self) -> bool {
        matches!(
            self,
            Self::References
                | Self::Rename
                | Self::CallHierarchy
                | Self::TypeHierarchy
                | Self::WillRenameFiles
        )
    }

    /// Whether the server computes the answer from the content of every
    /// document it has open, so stale ones must be resynced first.
    pub(crate) const fn reads_open_documents(self) -> bool {
        self.is_cross_file()
            || matches!(
                self,
                Self::CodeActions
                    | Self::Hover
                    | Self::Completions
                    | Self::SignatureHelp
                    | Self::Definition
                    | Self::Declaration
                    | Self::Implementation
                    | Self::TypeDefinition
                    | Self::InlayHints
            )
    }

    /// Whether the answer is a set of edits, which must not be computed from
    /// content the disk no longer holds.
    pub(crate) const fn produces_edits(self) -> bool {
        matches!(
            self,
            Self::Rename | Self::CodeActions | Self::WillRenameFiles
        )
    }

    /// Whether a request gated on this capability may be dispatched against
    /// a server with `caps`. Unknown capabilities (`None`) are assumed
    /// supported, mirroring [`Translator::require_capability`]'s fail-open
    /// stance.
    pub(crate) const fn is_available(self, caps: Option<&lsp_types::ServerCapabilities>) -> bool {
        match caps {
            Some(caps) => self.is_supported(caps),
            None => true,
        }
    }

    /// Whether `caps` advertises support for this capability.
    #[expect(clippy::too_many_lines, reason = "one match arm per capability")]
    pub(crate) const fn is_supported(self, caps: &lsp_types::ServerCapabilities) -> bool {
        match self {
            Self::Completions => caps.completion_provider.is_some(),
            Self::SignatureHelp => caps.signature_help_provider.is_some(),
            Self::InlayHints => matches!(
                caps.inlay_hint_provider,
                Some(
                    lsp_types::InlayHintProvider::Bool(true)
                        | lsp_types::InlayHintProvider::InlayHintOptions(_)
                        | lsp_types::InlayHintProvider::InlayHintRegistrationOptions(_)
                )
            ),
            Self::Hover => matches!(
                caps.hover_provider,
                Some(
                    lsp_types::HoverProvider::Bool(true)
                        | lsp_types::HoverProvider::HoverOptions(_)
                )
            ),
            Self::Definition => matches!(
                caps.definition_provider,
                Some(
                    lsp_types::DefinitionProvider::Bool(true)
                        | lsp_types::DefinitionProvider::DefinitionOptions(_)
                )
            ),
            Self::References => matches!(
                caps.references_provider,
                Some(
                    lsp_types::ReferencesProvider::Bool(true)
                        | lsp_types::ReferencesProvider::ReferenceOptions(_)
                )
            ),
            Self::Implementation => matches!(
                caps.implementation_provider,
                Some(
                    lsp_types::ImplementationProvider::Bool(true)
                        | lsp_types::ImplementationProvider::ImplementationOptions(_)
                        | lsp_types::ImplementationProvider::ImplementationRegistrationOptions(_)
                )
            ),
            Self::TypeDefinition => matches!(
                caps.type_definition_provider,
                Some(
                    lsp_types::TypeDefinitionProvider::Bool(true)
                        | lsp_types::TypeDefinitionProvider::TypeDefinitionOptions(_)
                        | lsp_types::TypeDefinitionProvider::TypeDefinitionRegistrationOptions(_)
                )
            ),
            Self::CallHierarchy => matches!(
                caps.call_hierarchy_provider,
                Some(
                    lsp_types::CallHierarchyProvider::Bool(true)
                        | lsp_types::CallHierarchyProvider::CallHierarchyOptions(_)
                        | lsp_types::CallHierarchyProvider::CallHierarchyRegistrationOptions(_)
                )
            ),
            Self::Rename => matches!(
                caps.rename_provider,
                Some(
                    lsp_types::RenameProvider::Bool(true)
                        | lsp_types::RenameProvider::RenameOptions(_)
                )
            ),
            Self::FormatDocument => matches!(
                caps.document_formatting_provider,
                Some(
                    lsp_types::DocumentFormattingProvider::Bool(true)
                        | lsp_types::DocumentFormattingProvider::DocumentFormattingOptions(_)
                )
            ),
            Self::CodeActions => matches!(
                caps.code_action_provider,
                Some(
                    lsp_types::CodeActionProvider::Bool(true)
                        | lsp_types::CodeActionProvider::CodeActionOptions(_)
                )
            ),
            Self::DocumentSymbols => matches!(
                caps.document_symbol_provider,
                Some(
                    lsp_types::DocumentSymbolProvider::Bool(true)
                        | lsp_types::DocumentSymbolProvider::DocumentSymbolOptions(_)
                )
            ),
            Self::WorkspaceSymbols => matches!(
                caps.workspace_symbol_provider,
                Some(
                    lsp_types::WorkspaceSymbolProvider::Bool(true)
                        | lsp_types::WorkspaceSymbolProvider::WorkspaceSymbolOptions(_)
                )
            ),
            Self::Declaration => matches!(
                caps.declaration_provider,
                Some(
                    lsp_types::DeclarationProvider::Bool(true)
                        | lsp_types::DeclarationProvider::DeclarationOptions(_)
                        | lsp_types::DeclarationProvider::DeclarationRegistrationOptions(_)
                )
            ),
            Self::TypeHierarchy => matches!(
                caps.type_hierarchy_provider,
                Some(
                    lsp_types::TypeHierarchyProvider::Bool(true)
                        | lsp_types::TypeHierarchyProvider::TypeHierarchyOptions(_)
                        | lsp_types::TypeHierarchyProvider::TypeHierarchyRegistrationOptions(_)
                )
            ),
            Self::PrepareRename => matches!(
                caps.rename_provider,
                Some(lsp_types::RenameProvider::RenameOptions(
                    lsp_types::RenameOptions {
                        prepare_provider: Some(true),
                        ..
                    }
                ))
            ),
            Self::DocumentHighlights => matches!(
                caps.document_highlight_provider,
                Some(
                    lsp_types::DocumentHighlightProvider::Bool(true)
                        | lsp_types::DocumentHighlightProvider::DocumentHighlightOptions(_)
                )
            ),
            Self::FormatRange => matches!(
                caps.document_range_formatting_provider,
                Some(
                    lsp_types::DocumentRangeFormattingProvider::Bool(true)
                        | lsp_types::DocumentRangeFormattingProvider::DocumentRangeFormattingOptions(_)
                )
            ),
            Self::SelectionRange => matches!(
                caps.selection_range_provider,
                Some(
                    lsp_types::SelectionRangeProvider::Bool(true)
                        | lsp_types::SelectionRangeProvider::SelectionRangeOptions(_)
                        | lsp_types::SelectionRangeProvider::SelectionRangeRegistrationOptions(_)
                )
            ),
            Self::FoldingRange => matches!(
                caps.folding_range_provider,
                Some(
                    lsp_types::FoldingRangeProvider::Bool(true)
                        | lsp_types::FoldingRangeProvider::FoldingRangeOptions(_)
                        | lsp_types::FoldingRangeProvider::FoldingRangeRegistrationOptions(_)
                )
            ),
            Self::WillRenameFiles => matches!(
                caps.workspace,
                Some(lsp_types::WorkspaceOptions {
                    file_operations: Some(lsp_types::FileOperationOptions {
                        will_rename: Some(_),
                        ..
                    }),
                    ..
                })
            ),
        }
    }
}

impl serde::Serialize for Capability {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Serialized as the `ServerCapabilities` field name its `Display` prints.
impl schemars::JsonSchema for Capability {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Capability".into()
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let mut schema = crate::spelling::spelled_schema::<Self>();
        schema.insert(
            "description".to_owned(),
            "LSP server capability the tool is gated on.".into(),
        );
        schema
    }
}

/// A file's detected language plus its React base-language fallback
/// (`typescriptreact` -> `typescript`), in resolution order.
///
/// Single source of the candidate order for enforcement and the
/// `get_tool_support` snapshot, so an explicit `typescriptreact` server still
/// wins over the `typescript` fallback in both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LanguageCandidates {
    language: LanguageId,
    base: Option<LanguageId>,
}

impl LanguageCandidates {
    pub(super) fn new(language: LanguageId) -> Self {
        let base = base_language_id(&language);
        Self { language, base }
    }

    pub(super) const fn language(&self) -> &LanguageId {
        &self.language
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &LanguageId> {
        std::iter::once(&self.language).chain(self.base.as_ref())
    }
}

/// Outcome of resolving a per-document tool route against the registries,
/// shared by enforcement ([`Translator::client_for_file`]) and the
/// `get_tool_support` snapshot so the two cannot disagree.
#[derive(Debug)]
pub(super) enum RouteLookup<T> {
    /// The routed server is registered; `T` is whatever the registry lookup returned.
    Registered(ServerId, T),
    /// The routed server is expected but has not registered yet.
    Initializing(ServerId),
    /// The routed server starts on demand and is not running, or is being
    /// started or stopped.
    Dormant(ServerId, IdleState),
    /// The routed server failed to start and no catch-all is left to wait
    /// for. Only seen while a router read races a settlement, since a settled
    /// router drops such a route.
    Failed(Box<ServerSpawnFailure>),
    /// The router names a server that is neither registered, expected nor
    /// recorded as failed.
    Dangling {
        language: LanguageId,
        server_id: ServerId,
    },
    /// No candidate language has a route for the tool.
    Unrouted,
}

/// Resolve the first candidate language with a route, then classify that
/// route's server. `resolve`, `registered`, `is_expected`,
/// `pending_catch_all` and `startup_failure` are separate closures so a caller
/// backed by independent locks never holds two at once.
///
/// A route naming a failed server whose language's catch-all is still
/// initializing (FR-007: the route is not bound to it yet) is `Initializing`
/// naming that catch-all, the retryable state, rather than a terminal failure.
pub(super) fn lookup_route<T>(
    candidates: &LanguageCandidates,
    resolve: impl Fn(&LanguageId) -> Option<ServerId>,
    registered: impl Fn(&ServerId) -> Option<T>,
    is_expected: impl Fn(&ServerId) -> bool,
    idle: impl Fn(&ServerId) -> Option<IdleState>,
    pending_catch_all: impl Fn(&LanguageId) -> Option<ServerId>,
    startup_failure: impl Fn(&ServerId) -> Option<ServerSpawnFailure>,
) -> RouteLookup<T> {
    for language in candidates.iter() {
        let Some(server_id) = resolve(language) else {
            continue;
        };
        return if let Some(found) = registered(&server_id) {
            RouteLookup::Registered(server_id, found)
        } else if let Some(state) = idle(&server_id) {
            RouteLookup::Dormant(server_id, state)
        } else if is_expected(&server_id) {
            RouteLookup::Initializing(server_id)
        } else if let Some(catch_all) = pending_catch_all(language) {
            RouteLookup::Initializing(catch_all)
        } else if let Some(failure) = startup_failure(&server_id) {
            RouteLookup::Failed(Box::new(failure))
        } else {
            RouteLookup::Dangling {
                language: language.clone(),
                server_id,
            }
        };
    }
    RouteLookup::Unrouted
}

/// The catch-all of `language` if it is still expected to register, read from
/// the same `servers` guard as the rest of the lookup.
fn pending_catch_all(
    routes: &RouteTable,
    servers: &super::servers::Servers,
    language: &LanguageId,
) -> Option<ServerId> {
    routes
        .catch_all_for(language)
        .filter(|catch_all| servers.is_expected(catch_all))
        .cloned()
}

/// Where a file's diagnostics-route server stands, as seen by the cache-only
/// diagnostics readers.
///
/// Resolved by [`Translator::diagnostics_route_for_path`] with the same rules
/// as [`Translator::client_for_file`], so reading cached diagnostics cannot
/// disagree with the pull tool about whether a server exists.
#[derive(Debug)]
pub enum DiagnosticsRoute {
    /// The routed server is registered.
    Live(ServerId),
    /// The routed server is expected but has not registered yet.
    Initializing(ServerId),
    /// The routed server starts on demand and is not running.
    Dormant(ServerId),
    /// The server that would have served the file failed to start.
    FailedToStart(Box<ServerSpawnFailure>),
    /// No server is configured for the file's language.
    Unrouted,
}

impl DiagnosticsRoute {
    /// The routed server's id while it is registered, still starting or
    /// dormant.
    pub(crate) const fn server_id(&self) -> Option<&ServerId> {
        match self {
            Self::Live(id) | Self::Initializing(id) | Self::Dormant(id) => Some(id),
            Self::FailedToStart(_) | Self::Unrouted => None,
        }
    }

    /// Whether the server failed to start.
    pub(crate) const fn is_failed(&self) -> bool {
        matches!(self, Self::FailedToStart(_))
    }

    /// The startup failure, if the server failed to start.
    ///
    /// For subscription paths, where a still-starting server is fine (updates
    /// will follow) but a failed one never publishes anything.
    pub(crate) fn into_startup_failure(self) -> Option<Box<ServerSpawnFailure>> {
        match self {
            Self::FailedToStart(failure) => Some(failure),
            Self::Live(_) | Self::Initializing(_) | Self::Dormant(_) | Self::Unrouted => None,
        }
    }

    /// Gates a cache read on the route: the live server's id, or `None` when
    /// no server is configured (an empty cache is then the honest answer).
    ///
    /// # Errors
    ///
    /// [`Error::ServerInitializing`] while the server is still starting,
    /// [`Error::ServerNotStarted`] while it is dormant,
    /// [`Error::ServerFailedToStart`] once it failed to start.
    pub(crate) fn into_read_result(self) -> Result<Option<ServerId>> {
        match self {
            Self::Live(id) => Ok(Some(id)),
            Self::Unrouted => Ok(None),
            Self::Initializing(server_id) => Err(Error::ServerInitializing { server_id }),
            Self::Dormant(server_id) => Err(Error::ServerNotStarted { server_id }),
            Self::FailedToStart(failure) => Err(Error::ServerFailedToStart(failure)),
        }
    }
}

/// Outcome of resolving a workspace-wide tool route; see [`RouteLookup`].
#[derive(Debug, PartialEq, Eq)]
pub(super) enum WorkspaceRouteLookup {
    /// The resolved server is registered.
    Registered(ServerId),
    /// The resolved server is expected but has not registered yet.
    Initializing(ServerId),
    /// The resolved server starts on demand and is not running.
    Dormant(ServerId),
    /// The router resolved a server that is neither registered nor expected.
    Dangling(ServerId),
    /// Nothing is registered yet, but servers are still expected.
    AllInitializing,
    /// Nothing is registered and nothing is expected.
    NothingConfigured,
    /// Servers are registered, but none claims the tool and none is a catch-all.
    NoClaimant,
}

/// Resolve a workspace-wide tool route and classify the resolved server.
///
/// The closures are separate so a caller backed by independent locks never
/// holds two at once, as with [`lookup_route`].
pub(super) fn lookup_workspace_route(
    resolve: impl FnOnce() -> std::result::Result<ServerId, NoServerReason>,
    is_registered: impl Fn(&ServerId) -> bool,
    is_expected: impl Fn(&ServerId) -> bool,
    idle: impl Fn(&ServerId) -> Option<IdleState>,
    expected_is_empty: impl FnOnce() -> bool,
) -> WorkspaceRouteLookup {
    match resolve() {
        Ok(id) if is_registered(&id) => WorkspaceRouteLookup::Registered(id),
        Ok(id) if idle(&id).is_some() => WorkspaceRouteLookup::Dormant(id),
        Ok(id) if is_expected(&id) => WorkspaceRouteLookup::Initializing(id),
        Ok(id) => WorkspaceRouteLookup::Dangling(id),
        Err(NoServerReason::NothingRegistered) if expected_is_empty() => {
            WorkspaceRouteLookup::NothingConfigured
        }
        Err(NoServerReason::NothingRegistered) => WorkspaceRouteLookup::AllInitializing,
        Err(NoServerReason::NoClaimant) => WorkspaceRouteLookup::NoClaimant,
    }
}

/// The error that explains a routing failure for `path` better than the
/// routing itself does: it is missing or not a regular file.
async fn unreadable_path_error(path: &Path) -> Option<Error> {
    match tokio::fs::metadata(path).await {
        Ok(meta) if meta.is_file() => None,
        Ok(_) => Some(Error::NotARegularFile(path.to_path_buf())),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Some(Error::FileIo {
            path: path.to_path_buf(),
            source,
        }),
        Err(_) => None,
    }
}

/// The failure of the server `configured` would have used for `tool` in the
/// first of `candidates` that has one, as the live router no longer routes to
/// it. Shared by tool calls and `get_tool_support`, so both name one server.
pub(super) fn configured_failure<T>(
    configured: &RouteTable,
    candidates: &LanguageCandidates,
    tool: ToolKind,
    failure_of: impl Fn(&ServerId) -> Option<T>,
) -> Option<T> {
    candidates
        .iter()
        .find_map(|lang| failure_of(configured.resolve(lang, tool)?))
}

/// Whether `failure` is a refusal by untrusted-workspace mode rather than a
/// startup error.
pub(super) const fn is_untrusted_refusal(failure: &ServerSpawnFailure) -> bool {
    matches!(failure.reason, StartupFailure::RefusedUntrustedWorkspace(_))
}

/// Where one eligible server of a workspace-wide fan-out stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MemberPresence {
    /// Registered with the translator.
    Registered,
    /// Expected to register but has not yet.
    Initializing,
    /// Neither registered nor expected: it failed to start or is gone.
    Absent,
    /// Starts on demand and is not running; a fan-out starts it only when it
    /// is an instance of a `per_root` entry.
    Dormant,
}

/// The two or more servers a workspace-wide search fans out over, in config
/// order: the first and at least one more, so a fan-out always has a head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FanOutMembers {
    first: (ServerId, MemberPresence),
    rest: Vec<(ServerId, MemberPresence)>,
}

impl FanOutMembers {
    /// `None` below two members, where the single-server route applies.
    fn from_members(members: Vec<(ServerId, MemberPresence)>) -> Option<Self> {
        let mut members = members.into_iter();
        let first = members.next()?;
        let rest: Vec<_> = members.collect();
        (!rest.is_empty()).then_some(Self { first, rest })
    }

    /// Every member, in config order.
    pub(super) fn iter(&self) -> impl Iterator<Item = &(ServerId, MemberPresence)> {
        std::iter::once(&self.first).chain(&self.rest)
    }

    /// The first member and all the others, in config order.
    pub(super) fn into_parts(
        self,
    ) -> ((ServerId, MemberPresence), Vec<(ServerId, MemberPresence)>) {
        (self.first, self.rest)
    }
}

/// The servers a workspace-wide `tool` fans out over, in config order, each
/// with its presence, or `None` when fewer than two servers are eligible and
/// the single-server route applies.
///
/// Eligibility comes from the configured router (so a server that failed to
/// start still counts) minus every server untrusted-workspace mode refused.
/// The handler and `get_tool_support` both call this, so they cannot disagree
/// on the set.
pub(super) fn workspace_fan_out_members(
    configured: &ToolRouter,
    tool: ToolKind,
    is_refused: impl Fn(&ServerId) -> bool,
    is_registered: impl Fn(&ServerId) -> bool,
    is_expected: impl Fn(&ServerId) -> bool,
    idle: impl Fn(&ServerId) -> Option<IdleState>,
) -> Option<FanOutMembers> {
    let members = configured
        .workspace_candidates(tool)
        .into_iter()
        .filter(|id| !is_refused(id))
        .map(|id| {
            let presence = if is_registered(id) {
                MemberPresence::Registered
            } else if let Some(state) = idle(id) {
                match state {
                    IdleState::Starting => MemberPresence::Initializing,
                    IdleState::Dormant | IdleState::Stopping => MemberPresence::Dormant,
                }
            } else if is_expected(id) {
                MemberPresence::Initializing
            } else {
                MemberPresence::Absent
            };
            (id.clone(), presence)
        })
        .collect();
    FanOutMembers::from_members(members)
}

/// Fail with [`Error::CapabilityNotSupported`] if `caps` is known and does
/// not advertise `capability`.
pub(super) fn check_capability(
    server_id: &ServerId,
    caps: Option<&lsp_types::ServerCapabilities>,
    capability: Capability,
) -> Result<()> {
    capability
        .is_available(caps)
        .ok_or_else(|| Error::CapabilityNotSupported {
            server_id: server_id.clone(),
            capability,
        })
}

impl Translator {
    /// Validate that a path is within allowed workspace boundaries.
    ///
    /// # Errors
    ///
    /// Returns `Error::NoWorkspaceRoots` if no workspace roots are
    /// configured (fails closed), or `Error::PathOutsideWorkspace` if the
    /// path is outside all configured workspace roots.
    pub(crate) async fn validate_path(&self, path: &ClientPath) -> Result<WorkspacePath> {
        self.workspace_roots.validate(path).await
    }

    /// Resolve the client and routing identity for `path`/`tool`, starting a
    /// dormant server and giving a dead one a chance to be respawned first.
    ///
    /// Thin async wrapper around [`Self::client_for_file`] (kept
    /// synchronous so its existing unit tests don't need a runtime): this is
    /// the entry point async handlers call instead, so a dead server is
    /// transparently replaced before its stale client is handed back. The
    /// returned lease keeps the server from an idle stop, and the pending file
    /// changes were flushed to it.
    pub(super) async fn resolve_client_for_file(
        &self,
        path: &Path,
        tool: ToolKind,
    ) -> Result<(ServerId, LspClient, RouteLease)> {
        let deadline = self.on_demand_deadline();
        loop {
            let (id, _) = match self.client_for_file(path, tool) {
                Ok(routed) => routed,
                Err(Error::ServerNotStarted { server_id }) => {
                    // Boxed to keep every handler's future small.
                    Box::pin(self.start_on_demand(&server_id, deadline, BackoffPolicy::Honor))
                        .await?;
                    continue;
                }
                // A directory or a missing file has no language to blame.
                Err(routing) => {
                    return Err(unreadable_path_error(path).await.unwrap_or(routing));
                }
            };
            Box::pin(self.respawn_if_dead(&id)).await?;
            // Stopped for idleness meanwhile: route again.
            let Some((client, lease)) = lock_std(&self.servers).lease(&id) else {
                continue;
            };
            Box::pin(self.flush_changes(&client)).await;
            return Ok((id, client, lease));
        }
    }

    /// Resolve the server that should handle `tool` for the file at `path`,
    /// returning both its routing identity and a cloned client.
    ///
    /// Tries the file's detected language first, then (if that has no route)
    /// its React base language (`.tsx` falling back from `typescriptreact` to
    /// `typescript`, and similarly for `.jsx`) -- in that order, so an
    /// explicit `typescriptreact` server still wins over the `typescript`
    /// fallback when both are configured.
    ///
    /// Clones the router, then reads every closure's answer from one `servers`
    /// guard (registered, expected, pending catch-all, failure) — every guard is
    /// dropped before this method returns.
    pub(super) fn client_for_file(
        &self,
        path: &Path,
        tool: ToolKind,
    ) -> Result<(ServerId, LspClient)> {
        let candidates = self.language_candidates(path);
        match self.lookup(&candidates, path, tool) {
            RouteLookup::Registered(id, client) => Ok((id, client)),
            // A route naming a server that is still initializing (e.g. a
            // large Unity solution loading via OmniSharp) -- tell the caller
            // to wait and retry rather than implying no server is configured.
            RouteLookup::Initializing(server_id) => Err(Error::ServerInitializing { server_id }),
            // Only a request that may start it handles this.
            RouteLookup::Dormant(server_id, _) => Err(Error::ServerNotStarted { server_id }),
            RouteLookup::Failed(failure) => Err(Error::ServerFailedToStart(failure)),
            // Unreachable once every server has settled and the router was
            // re-derived (`Translator::rebind_router_to_settled`) -- a route
            // can only name a registered, pending or failed server. Logged rather than
            // `debug_assert!`-panicked: this method is reachable by any
            // library consumer calling `with_router` without registering
            // matching clients, not just internal misuse.
            RouteLookup::Dangling {
                language,
                server_id,
            } => {
                tracing::error!(
                    %server_id,
                    %tool,
                    "router route names a server that is neither registered nor expected"
                );
                Err(Error::NoServerForTool {
                    language_id: language,
                    tool,
                })
            }
            RouteLookup::Unrouted => {
                if let Some(failure) = self.startup_failure_for_candidates(path, &candidates, tool)
                {
                    return Err(Error::ServerFailedToStart(Box::new(failure)));
                }
                // Read again: a server may have settled during the lookup.
                let has_language = {
                    let router = self.router_snapshot();
                    let table = router.table_for(path);
                    candidates.iter().any(|lang| table.has_language(lang))
                };
                let language = candidates.language().clone();
                if has_language {
                    Err(Error::NoServerForTool {
                        language_id: language,
                        tool,
                    })
                } else {
                    Err(Error::NoServerForLanguage {
                        language,
                        file: FileKey::of(path),
                        patterns: Arc::clone(&self.file_patterns),
                    })
                }
            }
        }
    }

    /// The route of `path` for `tool`, with every answer about a server read
    /// from one `servers` guard.
    fn lookup(
        &self,
        candidates: &LanguageCandidates,
        path: &Path,
        tool: ToolKind,
    ) -> RouteLookup<LspClient> {
        let router = self.router_snapshot();
        let table = router.table_for(path);
        let servers = lock_std(&self.servers);
        lookup_route(
            candidates,
            |lang| table.resolve(lang, tool).cloned(),
            |id| servers.client(id),
            |id| servers.is_expected(id),
            |id| servers.idle_state(id),
            |lang| pending_catch_all(table, &servers, lang),
            |id| servers.failure(id).cloned(),
        )
    }

    /// The detected language of `path` plus its React base-language fallback.
    pub(super) fn language_candidates(&self, path: &Path) -> LanguageCandidates {
        LanguageCandidates::new(self.language_map.detect(path))
    }

    /// The startup failure of the server the pre-rebind routing table would
    /// have used for `tool` in the first of `languages` that has one.
    ///
    /// Only consulted once no live route exists: a surviving catch-all
    /// still serves the request, so a failed explicit server never masks it.
    fn startup_failure_for_candidates(
        &self,
        path: &Path,
        candidates: &LanguageCandidates,
        tool: ToolKind,
    ) -> Option<ServerSpawnFailure> {
        let configured = self.configured_router.table_for(path);
        configured_failure(configured, candidates, tool, |id| self.startup_failure(id))
    }

    /// Classify the diagnostics-route server for `path`'s detected language.
    ///
    /// Mirrors [`Self::client_for_file`]'s language-candidate order and
    /// registered/expected/failed classification, so a cache-only caller
    /// (`get_cached_diagnostics`, the diagnostics resource) can tell an empty
    /// cache from a server that is still starting or never started.
    ///
    /// The id of a [`DiagnosticsRoute::Live`] route is stable across a
    /// respawn (only the registered client behind it changes), unlike
    /// `NotificationCache::diagnostics_owner`, which a respawn clears -- so it
    /// is what the push-degraded flag (#359) is keyed on.
    #[must_use]
    pub(crate) fn diagnostics_route_for_path(&self, path: &Path) -> DiagnosticsRoute {
        let candidates = self.language_candidates(path);
        match self.lookup(&candidates, path, ToolKind::Diagnostics) {
            RouteLookup::Registered(id, _) => DiagnosticsRoute::Live(id),
            RouteLookup::Initializing(id) | RouteLookup::Dormant(id, IdleState::Starting) => {
                DiagnosticsRoute::Initializing(id)
            }
            RouteLookup::Dormant(id, IdleState::Dormant | IdleState::Stopping) => {
                DiagnosticsRoute::Dormant(id)
            }
            RouteLookup::Failed(failure) => DiagnosticsRoute::FailedToStart(failure),
            RouteLookup::Dangling { server_id, .. } => {
                tracing::error!(
                    %server_id,
                    "router diagnostics route names a server that is neither registered nor expected"
                );
                DiagnosticsRoute::Unrouted
            }
            RouteLookup::Unrouted => self
                .startup_failure_for_candidates(path, &candidates, ToolKind::Diagnostics)
                .map_or(DiagnosticsRoute::Unrouted, |failure| {
                    DiagnosticsRoute::FailedToStart(Box::new(failure))
                }),
        }
    }

    /// As [`Self::diagnostics_route_for_path`], for a canonical diagnostics
    /// resource URI; a URI that does not parse is [`DiagnosticsRoute::Unrouted`].
    #[must_use]
    pub(crate) fn diagnostics_route_for_uri(
        &self,
        uri: &DiagnosticsResourceUri,
    ) -> DiagnosticsRoute {
        parse_uri(uri.as_str()).map_or(DiagnosticsRoute::Unrouted, |path| {
            self.diagnostics_route_for_path(path.as_path())
        })
    }

    /// Validate `file_path`, then resolve its routed client via
    /// [`Self::resolve_client_for_file`] (respawn-aware), without opening
    /// the document.
    ///
    /// Split out from [`Self::prepare_document_for_path`] so [`Self::prepare_gated_document`]
    /// can check the routed server's capabilities *before* `ensure_open` sends
    /// `textDocument/didOpen` -- a server rejected by the gate should never
    /// observe an open notification for a request it can't service.
    async fn resolve_validated_client_for_file(
        &self,
        file_path: &ClientPath,
        tool: ToolKind,
    ) -> Result<Routed> {
        let validated_path = self.validate_path(file_path).await?;
        let (server_id, client, lease) = self
            .resolve_client_for_file(validated_path.as_path(), tool)
            .await?;
        Ok(Routed {
            server_id,
            client,
            lease,
            path: validated_path,
        })
    }

    /// As [`Self::resolve_validated_client_for_file`], but for a caller that
    /// already has a `&Path` it validated itself (e.g. `parse_file_uri`'s
    /// return value). `path` is trusted to already be validated -- this does
    /// *not* re-`canonicalize`/re-check it against workspace roots, unlike
    /// the `&str` overload above, which always validates an untrusted MCP
    /// input from scratch.
    async fn resolve_validated_client_for_path(
        &self,
        path: &WorkspacePath,
        tool: ToolKind,
    ) -> Result<Routed> {
        let (server_id, client, lease) = self.resolve_client_for_file(path.as_path(), tool).await?;
        Ok(Routed {
            server_id,
            client,
            lease,
            path: path.clone(),
        })
    }

    /// [`Self::prepare_document_for_path`] after validating `file_path`.
    #[cfg(test)]
    pub(super) async fn prepare_document(
        &self,
        file_path: &ClientPath,
        tool: ToolKind,
    ) -> Result<PreparedDocument> {
        let path = self.validate_path(file_path).await?;
        self.prepare_document_for_path(&path, tool).await
    }

    /// Resolve the LSP client and ensure the document is open.
    ///
    /// This is the "prepare" phase shared by every LSP-round-trip handler:
    /// it selects the client (respawn-aware) and calls `ensure_open`, which locks the document tracker's state only
    /// for the given path. The returned client and URI are owned values, so
    /// the caller can issue the actual LSP request (the "execute" phase)
    /// without holding any lock across the network round trip.
    ///
    /// `ensure_open`'s own awaits (a `stat`, optionally a re-read of the
    /// file, and the `textDocument/didOpen`/`didChange` notify) run under a
    /// lock scoped to the validated path alone — see [`DocumentTracker::ensure_open`](crate::bridge::state::DocumentTracker::ensure_open)
    /// — so a slow or wedged language server cannot stall preparation
    /// calls for unrelated files. (Per-tool routing, #228, means the same
    /// file can be routed to more than one server; a wedged server-A notify
    /// still holds this path's lock and can therefore delay a healthy
    /// server-B call for that *same* file.)
    pub(super) async fn prepare_document_for_path(
        &self,
        path: &WorkspacePath,
        tool: ToolKind,
    ) -> Result<PreparedDocument> {
        let Routed {
            server_id,
            client,
            lease,
            path,
        } = self.resolve_validated_client_for_path(path, tool).await?;
        self.open_prepared(server_id, client, &path, Access::Use, Some(lease))
            .await
    }

    /// Marks `validated_path` in flight, then opens it via `ensure_open`.
    ///
    /// The guard is taken before `ensure_open` so there is no window between
    /// the path lock releasing and the guard taking effect (#503); it is
    /// dropped with the error on failure.
    pub(super) async fn open_prepared(
        &self,
        server_id: ServerId,
        client: LspClient,
        validated_path: &WorkspacePath,
        access: Access,
        lease: Option<RouteLease>,
    ) -> Result<PreparedDocument> {
        let in_flight = self
            .document_tracker
            .mark_in_flight(validated_path.as_path());
        let progress_mark = client.load_window().mark();
        // Drained unconditionally, before propagating `ensure_open`'s
        // result: even on its error path (e.g. a `didOpen`/`didChange`
        // notify failure), `DocumentTracker::open` may already have evicted
        // a *different*, unrelated document and queued its `didClose` --
        // returning early via `?` before this would lose that queued close,
        // leaving the tracker desynced from that server (#495 S5).
        let result = self
            .document_tracker
            .ensure_open(OpenRequest::new(
                validated_path,
                &self.workspace_roots,
                &server_id,
                &client,
                access,
            ))
            .await;
        match result {
            Ok(uri) => {
                self.flush_pending_closes().await;
                Ok(PreparedDocument {
                    server_id,
                    client,
                    uri,
                    path: validated_path.as_path().to_path_buf(),
                    progress_mark,
                    _in_flight: in_flight,
                    _lease: lease,
                })
            }
            Err(error) => {
                // Released first, so this call does not count itself as a user.
                drop(in_flight);
                if matches!(
                    &error,
                    Error::FileIo { source, .. } if source.kind() == std::io::ErrorKind::NotFound
                ) {
                    self.forget_vanished_documents(&[validated_path.as_path().to_path_buf()])
                        .await;
                }
                self.flush_pending_closes().await;
                Err(error)
            }
        }
    }

    /// Drops tracked documents whose files were deleted or moved, closing them
    /// in every server and dropping their cached diagnostics.
    ///
    /// For an open document the client owns the content, so a server would keep
    /// answering for a missing file. Each call stats at most
    /// [`MAX_VANISH_STATS_PER_CALL`] paths, resuming where the previous one
    /// stopped, and only a `NotFound` removes an entry. Returns the paths
    /// dropped, which [`Self::take_vanished`] also yields for announcement.
    pub(crate) async fn prune_vanished_documents(&self) -> Vec<PathBuf> {
        let candidates = self.next_vanish_candidates();
        let checked = on_blocking_pool(BackgroundTask::VanishedFileCheck, move || {
            missing_paths(candidates)
        })
        .await;
        let gone = match checked {
            Ok(gone) => gone,
            Err(error) => {
                tracing::warn!(error = %ErrorChain(&error), "checking for vanished files failed");
                return Vec::new();
            }
        };
        let dropped = self.forget_vanished_documents(&gone).await;
        if !dropped.is_empty() {
            self.flush_pending_closes().await;
        }
        dropped
    }

    /// The tracked paths the next check stats, advancing the cursor.
    fn next_vanish_candidates(&self) -> Vec<PathBuf> {
        let mut last = lock_std(&self.vanish_cursor);
        let candidates = self
            .document_tracker
            .paths_after(last.as_deref(), MAX_VANISH_STATS_PER_CALL);
        if let Some(path) = candidates.last() {
            *last = Some(path.clone());
        }
        candidates
    }

    /// Forgets each of `paths` that is not in use, with its cached
    /// diagnostics, returning the ones dropped.
    pub(super) async fn forget_vanished_documents(&self, paths: &[PathBuf]) -> Vec<PathBuf> {
        let (dropped, uris): (Vec<PathBuf>, Vec<lsp_types::Uri>) = paths
            .iter()
            .filter_map(|path| match self.document_tracker.forget_vanished(path) {
                Forget::Removed(uri) => Some((path.clone(), uri)),
                Forget::Busy | Forget::Absent => None,
            })
            .unzip();
        if let Some(cache) = &self.notification_cache
            && !uris.is_empty()
        {
            let mut cache = cache.lock().await;
            for uri in &uris {
                cache.forget_file(uri);
            }
        }
        // Queued after the cache is cleared, so a re-read sees no diagnostics.
        queue_vanished(&mut lock_std(&self.vanished), &dropped);
        dropped
    }

    /// Drains the files dropped as vanished since the last call, for whoever
    /// can announce them to resource subscribers.
    pub(crate) fn take_vanished(&self) -> Vec<PathBuf> {
        lock_std(&self.vanished).drain(..).collect()
    }

    /// Rejects a position whose line lies beyond the end of `doc`'s tracked
    /// content, before any LSP request is made.
    ///
    /// Runs after the gates in `prepare_gated_document`, so an indexing wait
    /// precedes the check. A document that is no longer tracked passes: its
    /// extent is unknown, and the server stays the authority.
    ///
    /// # Errors
    ///
    /// Returns [`Error::PositionBeyondDocument`] when the line is past the end.
    pub(super) fn require_line_in_document(
        &self,
        doc: &PreparedDocument,
        position: Position,
    ) -> Result<()> {
        let line = position.line();
        match self
            .document_tracker
            .line_presence(doc.path(), position.lsp_line())
        {
            LinePresence::Present => Ok(()),
            LinePresence::Beyond { last_line } => {
                Err(Error::PositionBeyondDocument { line, last_line })
            }
            LinePresence::Untracked => {
                tracing::debug!(
                    line = line.get(),
                    "skipping the line check for an untracked document"
                );
                Ok(())
            }
        }
    }

    /// Like [`Self::prepare_document_for_path`], but checks `capability` against the
    /// routed server's `ServerCapabilities` *before* opening the document --
    /// see [`Self::resolve_client_for_file`]'s doc comment for why the
    /// ordering matters. When `indexing_gate` is
    /// [`IndexingGate::Required`], also waits for
    /// [`Self::wait_for_indexing_ready`] before opening the document, so a
    /// server still indexing never receives (or answers from) an opened
    /// document it would otherwise be asked about.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CapabilityNotSupported`] if the routed server's
    /// `ServerCapabilities` explicitly does not advertise `capability`, or
    /// [`Error::WorkspaceIndexing`] if `indexing_gate` is
    /// [`IndexingGate::Required`] and the server is still indexing.
    pub(super) async fn prepare_gated_document(
        &self,
        file_path: &ClientPath,
        indexing_gate: IndexingGate,
    ) -> Result<PreparedDocument> {
        let routed = self
            .resolve_validated_client_for_file(file_path, indexing_gate.capability().tool_kind())
            .await?;
        self.finish_prepare_gated_document(routed, indexing_gate)
            .await
    }

    /// As [`Self::prepare_gated_document`], then rejects every one of
    /// `positions` whose line lies beyond the end of the opened document, so a
    /// tool taking a position or range treats an out-of-document line the same
    /// way whichever language server answers (#641).
    ///
    /// The line check runs after the capability and indexing gates, so a
    /// refusal by a gate comes first; characters are never rejected.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::prepare_gated_document`], and
    /// [`Error::PositionBeyondDocument`] for the first position past the end.
    pub(super) async fn prepare_positioned_document(
        &self,
        file_path: &ClientPath,
        indexing_gate: IndexingGate,
        positions: &[Position],
    ) -> Result<PreparedDocument> {
        let doc = self
            .prepare_gated_document(file_path, indexing_gate)
            .await?;
        self.require_lines_in_document(&doc, positions)?;
        Ok(doc)
    }

    /// As [`Self::prepare_gated_document`], but for a caller that already
    /// has a `&Path` it validated itself (e.g. `handle_incoming_calls`/`handle_outgoing_calls`,
    /// via `parse_file_uri`) -- see [`Self::resolve_validated_client_for_path`]'s
    /// doc for why this skips re-validation.
    pub(super) async fn prepare_gated_document_for_path(
        &self,
        path: &WorkspacePath,
        indexing_gate: IndexingGate,
    ) -> Result<PreparedDocument> {
        let routed = self
            .resolve_validated_client_for_path(path, indexing_gate.capability().tool_kind())
            .await?;
        self.finish_prepare_gated_document(routed, indexing_gate)
            .await
    }

    /// Opens `file_path` for a name-resolving tool that discloses indexing
    /// instead of waiting for it, after the capability gate and the line check
    /// of every one of `positions`.
    ///
    /// Takes a [`DisclosedCapability`] rather than an [`IndexingGate`]: it never
    /// waits, so only the tools that disclose indexing can reach it.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::prepare_positioned_document`], without the
    /// indexing wait.
    pub(super) async fn prepare_disclosed_document(
        &self,
        file_path: &ClientPath,
        capability: DisclosedCapability,
        positions: &[Position],
    ) -> Result<DisclosedDocument<'_>> {
        let capability = Capability::from(capability);
        let routed = self
            .resolve_validated_client_for_file(file_path, capability.tool_kind())
            .await?;
        let doc = self
            .open_checked(routed, capability, IndexingWait::Skip)
            .await?;
        self.require_lines_in_document(&doc, positions)?;
        Ok(DisclosedDocument::new(self, doc))
    }

    /// Checks that the server routed for `file_path` advertises `capability`,
    /// without opening the document.
    ///
    /// # Errors
    ///
    /// Returns the routing errors of [`Self::prepare_gated_document`] and
    /// [`Error::CapabilityNotSupported`].
    pub(super) async fn require_routed_capability(
        &self,
        file_path: &ClientPath,
        capability: Capability,
    ) -> Result<()> {
        let routed = self
            .resolve_validated_client_for_file(file_path, capability.tool_kind())
            .await?;
        self.require_capability(&routed.server_id, capability)
    }

    /// Shared tail of [`Self::prepare_gated_document`] and
    /// [`Self::prepare_gated_document_for_path`], once each has resolved and
    /// validated its own path: capability-gate, indexing-gate, then open.
    async fn finish_prepare_gated_document(
        &self,
        routed: Routed,
        indexing_gate: IndexingGate,
    ) -> Result<PreparedDocument> {
        let wait = match indexing_gate {
            IndexingGate::Required(_) => IndexingWait::Wait,
            IndexingGate::FileLocal(_) => IndexingWait::Skip,
        };
        self.open_checked(routed, indexing_gate.capability(), wait)
            .await
    }

    /// Capability-gates, optionally waits for indexing, then opens: the tail
    /// every document preparation shares.
    async fn open_checked(
        &self,
        routed: Routed,
        capability: Capability,
        wait: IndexingWait,
    ) -> Result<PreparedDocument> {
        let Routed {
            server_id,
            client,
            lease,
            path,
        } = routed;
        self.require_capability(&server_id, capability)?;
        if wait == IndexingWait::Wait {
            self.wait_for_indexing_ready(&server_id).await?;
        }
        if capability.reads_open_documents() {
            self.prune_vanished_documents().await;
            let refreshed = self.refresh_for_request(&server_id, &client).await;
            if let Refreshed::Behind(path) = refreshed
                && capability.produces_edits()
            {
                return Err(Error::DocumentsOutOfSync { server_id, path });
            }
        }
        self.open_prepared(server_id, client, &path, Access::Use, Some(lease))
            .await
    }

    fn require_lines_in_document(
        &self,
        doc: &PreparedDocument,
        positions: &[Position],
    ) -> Result<()> {
        positions
            .iter()
            .try_for_each(|position| self.require_line_in_document(doc, *position))
    }

    /// Sends the `textDocument/didClose` notifications still owed after
    /// `DocumentTracker`'s LRU eviction (#495), so a server's own open-document
    /// set does not keep growing even though mcpls's own tracking has stopped
    /// counting the document.
    ///
    /// `DocumentTracker` has no access to any server's [`LspClient`] --
    /// `self.servers` is the registry for that, kept one layer up in
    /// `Translator` -- so this is the chokepoint that reconciles its pending
    /// closes against it. Called after every `ensure_open` that could have
    /// triggered eviction, unconditionally, even when `ensure_open` itself
    /// returned an error, so a different, already-evicted document's close
    /// is never lost on that path (#495 S5).
    ///
    /// Claims, notifies and releases one path at a time, so a busy path is
    /// skipped (it stays pending) and no claim outlives its own notifies.
    /// The whole flush shares one [`FLUSH_PENDING_CLOSES_DEADLINE`]: it runs
    /// inline on the request path, so a wedged server must not add latency to
    /// unrelated calls. Paths not reached before the deadline stay pending.
    ///
    /// Best-effort: a failed close is logged and its debt dropped, never
    /// failing the request that triggered the eviction. A close whose send was
    /// cut short (the call was cancelled, or the deadline passed) stays owed.
    /// A wedged or dead server is respawned, and `forget_server` clears its
    /// history anyway. A server that is no longer registered is dropped the
    /// same way.
    pub(super) async fn flush_pending_closes(&self) {
        let flush = async {
            for path in self.document_tracker.pending_close_paths() {
                let Some(mut claim) = self.document_tracker.try_claim_pending_close(&path) else {
                    continue;
                };
                let owed: Vec<ServerId> = claim.servers().cloned().collect();
                for server_id in owed {
                    let Some(client) = lock_std(&self.servers).client(&server_id) else {
                        claim.settle(&server_id);
                        continue;
                    };
                    let sent = client
                        .notify_typed::<lsp_types::DidCloseTextDocumentNotification>(
                            lsp_types::DidCloseTextDocumentParams {
                                text_document: lsp_types::TextDocumentIdentifier {
                                    uri: claim.uri.clone(),
                                },
                            },
                        )
                        .await;
                    claim.settle(&server_id);
                    if let Err(err) = sent {
                        tracing::warn!(
                            %server_id,
                            path = %claim.path.display(),
                            error = %ErrorChain(&err),
                            "failed to notify evicted document's server of textDocument/didClose; \
                             dropping the close"
                        );
                    }
                }
            }
        };
        if tokio::time::timeout(FLUSH_PENDING_CLOSES_DEADLINE, flush)
            .await
            .is_err()
        {
            tracing::warn!(
                deadline = ?FLUSH_PENDING_CLOSES_DEADLINE,
                "flushing evicted documents' didClose notifications hit the deadline; paths not yet \
                 reached and the in-flight path's unsent closes stay pending"
            );
        }
    }

    /// Verify the routed server advertises support for a capability before
    /// dispatching a capability-gated LSP request.
    ///
    /// Production always registers an [`LspServer`](crate::lsp::LspServer) alongside its
    /// [`LspClient`] in the same `Translator::settle_started` step, so in
    /// practice a registered client always has known capabilities. If no
    /// `LspServer` is registered for `server_id` regardless -- a client
    /// registered without its server, which only happens in tests, or a
    /// narrow window during registration where the two maps are inserted
    /// under separate locks -- the capability is assumed supported rather
    /// than blocking the request: this mirrors the graceful-degradation
    /// stance used elsewhere in `Translator` when capability information is
    /// unavailable rather than known-absent.
    ///
    /// Note: this checks the `ServerCapabilities` snapshot captured at
    /// `initialize` time. A server that advertises a capability later via
    /// `client/registerCapability` (dynamic registration) is not reflected
    /// here and will be incorrectly rejected; mcpls does not currently apply
    /// dynamic registrations back onto the stored capabilities.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CapabilityNotSupported`] if the registered server's
    /// `ServerCapabilities` explicitly does not advertise `capability`.
    pub(super) fn require_capability(
        &self,
        server_id: &ServerId,
        capability: Capability,
    ) -> Result<()> {
        let servers = lock_std(&self.servers);
        check_capability(
            server_id,
            servers
                .server(server_id)
                .map(crate::lsp::LspServer::capabilities),
            capability,
        )
    }

    /// Returns true when the routed server's `codeActionProvider` capability
    /// advertises `resolveProvider: true` (per LSP 3.16, `CodeActionOptions`),
    /// meaning it will actually answer a `codeAction/resolve` follow-up
    /// request rather than merely receiving mcpls's client-side
    /// `resolve_support` advertisement (`lsp/lifecycle.rs`) with no server
    /// implementation behind it (#432).
    ///
    /// Unlike [`Self::require_capability`], an unregistered server (only
    /// possible in tests, see that method's doc comment) is treated as
    /// *not* supporting resolve rather than assumed-supported: resolve is a
    /// best-effort enhancement, so the safe default when capability
    /// information is unavailable is to skip the extra round-trip, not to
    /// risk it against a server that may not implement it.
    pub(super) fn code_action_resolve_supported(&self, server_id: &ServerId) -> bool {
        let servers = lock_std(&self.servers);
        matches!(
            servers
                .server(server_id)
                .map(crate::lsp::LspServer::capabilities)
                .and_then(|caps| caps.code_action_provider.as_ref()),
            Some(lsp_types::CodeActionProvider::CodeActionOptions(
                lsp_types::CodeActionOptions {
                    resolve_provider: Some(true),
                    ..
                }
            ))
        )
    }

    /// Returns true when the routed server's `completionProvider` advertises
    /// `resolveProvider: true`, meaning it answers `completionItem/resolve`.
    ///
    /// As [`Self::code_action_resolve_supported`], an unregistered server counts as
    /// not supporting resolve: resolve is a best-effort enhancement.
    pub(super) fn completion_resolve_supported(&self, server_id: &ServerId) -> bool {
        let servers = lock_std(&self.servers);
        servers
            .server(server_id)
            .map(crate::lsp::LspServer::capabilities)
            .and_then(|caps| caps.completion_provider.as_ref())
            .is_some_and(|options| options.resolve_provider == Some(true))
    }

    /// Parse and validate a file URI, returning the validated path.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The URI doesn't have a file:// scheme, carries an authority, or
    ///   otherwise cannot be converted to a path (see
    ///   [`crate::bridge::state::uri_to_path`])
    /// - The path is outside workspace boundaries
    pub(super) async fn parse_file_uri(&self, uri: &lsp_types::Uri) -> Result<WorkspacePath> {
        let path = crate::bridge::state::uri_to_path(uri)
            .ok_or_else(|| Error::NotFileUri(EchoedUri::new(uri.as_ref())))?;

        self.validate_path(&ClientPath::try_from(path)?).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::{Arc, Mutex as StdMutex};
    use std::{assert_matches, fs};

    use tempfile::TempDir;
    use tokio::io::BufReader;
    use tokio::sync::Mutex;
    use tokio::time::{Duration, timeout};
    use url::Url;

    use super::*;
    use crate::bridge::notifications::ReportedSeverity;
    use crate::bridge::state::Saves;
    use crate::bridge::translator::dto::{Position, WorkspaceQuery};
    use crate::bridge::translator::testing::*;
    use crate::bridge::{LocationContext, NotificationCache, ResultContext, WorkspaceRoots};
    use crate::config::{
        DocumentLimit, FileExtension, FilePattern, IndexingReadyTimeoutSecs, LanguageId,
        LanguageMap, LspServerConfig, PositionEncodings, SearchDepth, ServerCommand, SizeLimit,
        TimeoutSecs, ToolRouter, ToolSet,
    };
    use crate::error::Error;
    use crate::lsp::LspServer;
    use crate::test_lsp::client_path;

    type JsonValue = serde_json::Value;

    #[test]
    fn test_indexing_gate_capability_is_the_gated_capability() {
        assert_eq!(
            IndexingGate::Required(Capability::Hover).capability(),
            Capability::Hover
        );
        let file_local = [
            (
                FileLocalCapability::DocumentSymbols,
                Capability::DocumentSymbols,
            ),
            (FileLocalCapability::FoldingRange, Capability::FoldingRange),
            (
                FileLocalCapability::SelectionRange,
                Capability::SelectionRange,
            ),
            (
                FileLocalCapability::DocumentHighlights,
                Capability::DocumentHighlights,
            ),
            (
                FileLocalCapability::FormatDocument,
                Capability::FormatDocument,
            ),
            (FileLocalCapability::FormatRange, Capability::FormatRange),
        ];
        for (file_local, capability) in file_local {
            assert_eq!(IndexingGate::FileLocal(file_local).capability(), capability);
        }
    }

    #[test]
    fn test_client_for_file_server_initializing_when_expected() {
        // A configured/applicable language whose LSP client has not registered
        // yet (large solution still loading via OmniSharp) must surface
        // ServerInitializing — "wait and retry" — not NoServerForLanguage.
        let path = PathBuf::from("/ws/Assets/Scripts/Player.cs");
        let lang = LanguageMap::default().detect(&path);
        let id = ServerId::from(lang.clone());

        let translator = Translator::builder()
            .with_router(ToolRouter::catch_all([(
                id.clone(),
                LanguageId::new(lang).unwrap(),
            )]))
            .build();
        let mut expected = HashSet::new();
        expected.insert(id.clone());
        translator.set_expected_servers(expected);

        let err = translator
            .client_for_file(&path, ToolKind::Hover)
            .unwrap_err();
        assert_matches!(err, Error::ServerInitializing { server_id } if server_id == id);
    }

    #[test]
    fn test_client_for_file_no_server_when_not_expected() {
        // When no route is configured for the language at all, the error
        // stays NoServerForLanguage.
        let translator = Translator::builder().build();
        let path = PathBuf::from("/ws/Assets/Scripts/Player.cs");
        let lang = translator.language_map.detect(&path);

        let err = translator
            .client_for_file(&path, ToolKind::Hover)
            .unwrap_err();
        assert_matches!(err, Error::NoServerForLanguage { ref language, .. } if *language == lang);
    }

    use crate::test_lsp::test_extensions;

    fn not_found_failure(id: &ServerId, language: &str, command: &str) -> ServerSpawnFailure {
        ServerSpawnFailure {
            server_id: id.clone(),
            language_id: LanguageId::new(language).unwrap(),
            command: ServerCommand::new(command).unwrap(),
            reason: crate::error::StartupFailure::Spawn(Arc::new(Error::ServerNotFound {
                command: ServerCommand::new(command).unwrap(),
                io: std::io::Error::from(std::io::ErrorKind::NotFound),
            })),
        }
    }

    fn router_config(
        language: &str,
        name: &str,
        handles: Option<Vec<ToolKind>>,
    ) -> LspServerConfig {
        LspServerConfig {
            language_id: LanguageId::new(language).unwrap(),
            command: ServerCommand::from_static("sh").into(),
            args: crate::config::ServerArgs::default(),
            env: crate::config::ServerEnv::default(),
            file_patterns: vec![],
            initialization_options: None,
            settings: None,
            timeout_seconds: TimeoutSecs::new(5).unwrap(),
            request_timeout_seconds: TimeoutSecs::new(5).unwrap(),
            heuristics: None,
            name: Some(ServerId::new(name).unwrap()),
            handles: handles.map(|tools| ToolSet::new(tools).unwrap()),
            indexing: crate::bridge::IndexingPolicy::Auto,
            start: crate::config::StartPolicy::Eager,
            idle_stop_seconds: None,
            client_file_watching: None,
            root_uri: crate::config::RootUri::Workspace,
        }
    }

    /// #527: the sole server for a language failed to spawn, so the routing
    /// error carries the spawn failure and its install guidance instead of
    /// "no LSP server configured".
    #[test]
    fn test_client_for_file_reports_startup_failure_of_sole_server() {
        let id = ServerId::from_static("rust");
        let translator = Translator::builder()
            .with_extensions(test_extensions())
            .with_router(ToolRouter::catch_all([(
                id.clone(),
                LanguageId::from_static("rust"),
            )]))
            .build();
        translator.record_startup_failures(&[not_found_failure(&id, "rust", "rust-analyzer")]);
        translator.rebind_router(&HashSet::new());
        translator.clear_expected_servers();

        let err = translator
            .client_for_file(Path::new("/ws/main.rs"), ToolKind::Hover)
            .unwrap_err();

        let Error::ServerFailedToStart(failure) = &err else {
            panic!("expected ServerFailedToStart, got {err:?}");
        };
        assert_eq!(failure.server_id, id);
        let message = err.to_string();
        assert!(
            message.contains("rustup component add rust-analyzer"),
            "{message}"
        );
    }

    #[test]
    fn test_client_for_file_ignores_startup_failure_of_other_language() {
        let id = ServerId::from_static("rust");
        let translator = Translator::builder()
            .with_extensions(test_extensions())
            .with_router(ToolRouter::catch_all([(
                id.clone(),
                LanguageId::from_static("rust"),
            )]))
            .build();
        translator.record_startup_failures(&[not_found_failure(&id, "rust", "rust-analyzer")]);
        translator.rebind_router(&HashSet::new());
        translator.clear_expected_servers();

        let err = translator
            .client_for_file(Path::new("/ws/script.py"), ToolKind::Hover)
            .unwrap_err();

        assert_matches!(err, Error::NoServerForLanguage { .. }, "got {err:?}");
    }

    /// A failed explicit server must not mask a live catch-all it was
    /// rebound to.
    #[tokio::test]
    async fn test_client_for_file_live_catch_all_wins_over_failed_explicit_server() {
        let configs = [
            router_config("rust", "hover-only", Some(vec![ToolKind::Hover])),
            router_config("rust", "catch-all", None),
        ];
        let router = ToolRouter::from_configs(configs.iter()).unwrap();
        let hover_id = ServerId::from_static("hover-only");
        let live_id = ServerId::from_static("catch-all");

        let translator = Translator::builder()
            .with_extensions(test_extensions())
            .with_router(router)
            .build();
        let (client, _server) = fake_lsp_client();
        translator.register_client(live_id.clone(), client);
        translator.record_startup_failures(&[not_found_failure(&hover_id, "rust", "sh")]);
        translator.rebind_router(&HashSet::from([live_id.clone()]));
        translator.clear_expected_servers();

        let (id, _client) = translator
            .client_for_file(Path::new("/ws/main.rs"), ToolKind::Hover)
            .unwrap();

        assert_eq!(id, live_id);
    }

    /// A failed catch-all is reported for a tool the live explicit server
    /// does not claim.
    #[tokio::test]
    async fn test_client_for_file_reports_failed_catch_all_for_unclaimed_tool() {
        let configs = [
            router_config("rust", "hover-only", Some(vec![ToolKind::Hover])),
            router_config("rust", "catch-all", None),
        ];
        let router = ToolRouter::from_configs(configs.iter()).unwrap();
        let hover_id = ServerId::from_static("hover-only");
        let failed_id = ServerId::from_static("catch-all");

        let translator = Translator::builder()
            .with_extensions(test_extensions())
            .with_router(router)
            .build();
        let (client, _server) = fake_lsp_client();
        translator.register_client(hover_id.clone(), client);
        translator.record_startup_failures(&[not_found_failure(&failed_id, "rust", "sh")]);
        translator.rebind_router(&HashSet::from([hover_id]));
        translator.clear_expected_servers();

        let err = translator
            .client_for_file(Path::new("/ws/main.rs"), ToolKind::Definition)
            .unwrap_err();

        assert_matches!(&err, Error::ServerFailedToStart(f) if f.server_id == failed_id,
            "got {err:?}"
        );
    }

    /// `.tsx` resolves through its `typescript` base language, so a failure
    /// of the `typescript` server is reported for it too.
    #[test]
    fn test_client_for_file_reports_startup_failure_through_react_base_language() {
        let id = ServerId::from_static("typescript");
        let translator = Translator::builder()
            .with_extensions(test_extensions())
            .with_router(ToolRouter::catch_all([(
                id.clone(),
                LanguageId::from_static("typescript"),
            )]))
            .build();
        translator.record_startup_failures(&[not_found_failure(
            &id,
            "typescript",
            "typescript-language-server",
        )]);
        translator.rebind_router(&HashSet::new());
        translator.clear_expected_servers();

        let err = translator
            .client_for_file(Path::new("/ws/app.tsx"), ToolKind::Hover)
            .unwrap_err();

        assert_matches!(&err, Error::ServerFailedToStart(f) if f.server_id == id,
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn test_validate_path_no_workspace_roots_rejects_any_path() {
        let translator = Translator::builder().build();
        let temp_dir = TempDir::new().unwrap();
        let test_file = temp_dir.path().join("test.rs");
        fs::write(&test_file, "fn main() {}").unwrap();

        // With no workspace roots configured, access is rejected (fail closed)
        let result = translator.validate_path(&client_path(test_file)).await;
        assert_matches!(result, Err(Error::NoWorkspaceRoots(_)));
    }

    #[tokio::test]
    async fn test_validate_path_within_workspace() {
        let translator = Translator::builder();
        let temp_dir = TempDir::new().unwrap();
        let workspace_root = temp_dir.path().to_path_buf();
        let translator = translator
            .with_workspace_roots(WorkspaceRoots::from_paths(&[workspace_root]).unwrap())
            .build();

        let test_file = temp_dir.path().join("test.rs");
        fs::write(&test_file, "fn main() {}").unwrap();

        let result = translator.validate_path(&client_path(test_file)).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_validate_path_outside_workspace() {
        let translator = Translator::builder();
        let temp_dir1 = TempDir::new().unwrap();
        let temp_dir2 = TempDir::new().unwrap();

        // Set workspace root to temp_dir1
        let translator = translator
            .with_workspace_roots(
                WorkspaceRoots::from_paths(&[temp_dir1.path().to_path_buf()]).unwrap(),
            )
            .build();

        // Create file in temp_dir2 (outside workspace)
        let test_file = temp_dir2.path().join("test.rs");
        fs::write(&test_file, "fn main() {}").unwrap();

        let result = translator.validate_path(&client_path(test_file)).await;
        assert_matches!(result, Err(Error::PathOutsideWorkspace(_)));
    }

    /// #533: an outside path that does not exist must be rejected as outside
    /// the workspace, not leak its absence as `FileIo`.
    #[test]
    fn test_validate_path_nonexistent_outside_path_is_outside_workspace() {
        let root = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let roots = WorkspaceRoots::from_paths(&[root.path().to_path_buf()]).unwrap();

        let result = roots
            .validate_blocking(&client_path(outside.path().join("missing.rs")))
            .map(crate::bridge::WorkspacePath::into_path_buf);

        assert_matches!(result, Err(Error::PathOutsideWorkspace(_)));
    }

    #[test]
    fn test_validate_path_dotdot_escape_is_outside_workspace() {
        let root = TempDir::new().unwrap();
        let roots = WorkspaceRoots::from_paths(&[root.path().to_path_buf()]).unwrap();

        let result = roots
            .validate_blocking(&client_path(root.path().join("../escape.rs")))
            .map(crate::bridge::WorkspacePath::into_path_buf);

        assert_matches!(result, Err(Error::PathOutsideWorkspace(_)));
    }

    #[test]
    fn test_validate_path_dot_segments_inside_root_are_accepted() {
        let root = TempDir::new().unwrap();
        fs::create_dir(root.path().join("a")).unwrap();
        fs::write(root.path().join("b.rs"), "").unwrap();
        let roots = WorkspaceRoots::from_paths(&[root.path().to_path_buf()]).unwrap();

        let result = roots
            .validate_blocking(&client_path(root.path().join("./a/../b.rs")))
            .map(crate::bridge::WorkspacePath::into_path_buf);

        assert_eq!(
            result.unwrap(),
            dunce::canonicalize(root.path().join("b.rs")).unwrap()
        );
    }

    /// A client naming the workspace through a symlinked alias of the
    /// canonical root is admitted when the alias was precomputed.
    #[cfg(unix)]
    #[test]
    fn test_validate_path_symlink_alias_of_root_is_accepted() {
        let AliasFixture {
            dir: _dir,
            real,
            alias,
            roots,
        } = alias_fixture();
        fs::write(real.join("a.rs"), "").unwrap();

        let result = roots
            .validate_blocking(&client_path(alias.join("a.rs")))
            .map(crate::bridge::WorkspacePath::into_path_buf);

        assert_eq!(
            result.unwrap(),
            dunce::canonicalize(real.join("a.rs")).unwrap()
        );
    }

    /// `..` right after an alias root leaves both the alias and the canonical
    /// root, so the pre-check rejects it.
    #[cfg(unix)]
    #[test]
    fn test_validate_path_dotdot_after_alias_root_is_outside_workspace() {
        let AliasFixture {
            dir, alias, roots, ..
        } = alias_fixture();
        fs::write(dir.path().join("outside.rs"), "").unwrap();

        let result = roots
            .validate_blocking(&client_path(alias.join("../outside.rs")))
            .map(crate::bridge::WorkspacePath::into_path_buf);

        assert_matches!(result, Err(Error::PathOutsideWorkspace(_)));
    }

    /// Inside an alias root the pre-check admits the path, so a missing file
    /// is a plain I/O error.
    #[cfg(unix)]
    #[test]
    fn test_validate_path_missing_file_under_alias_root_is_file_io() {
        let AliasFixture {
            dir: _dir,
            alias,
            roots,
            ..
        } = alias_fixture();

        let result = roots
            .validate_blocking(&client_path(alias.join("missing.rs")))
            .map(crate::bridge::WorkspacePath::into_path_buf);

        assert_matches!(result, Err(Error::FileIo { .. }), "{result:?}");
    }

    /// A symlink inside an alias root that escapes the workspace is still
    /// rejected by the canonical check.
    #[cfg(unix)]
    #[test]
    fn test_validate_path_escaping_symlink_under_alias_root_is_outside_workspace() {
        let AliasFixture {
            dir: _dir,
            real,
            alias,
            roots,
        } = alias_fixture();
        let outside = TempDir::new().unwrap();
        fs::write(outside.path().join("secret.rs"), "").unwrap();
        std::os::unix::fs::symlink(outside.path(), real.join("link")).unwrap();

        let result = roots
            .validate_blocking(&client_path(alias.join("link/secret.rs")))
            .map(crate::bridge::WorkspacePath::into_path_buf);

        assert_matches!(result, Err(Error::PathOutsideWorkspace(_)));
    }

    /// A symlink inside the root pointing outside passes the lexical
    /// pre-check but must still fail the authoritative canonical check.
    #[cfg(unix)]
    #[test]
    fn test_validate_path_symlink_escaping_root_is_outside_workspace() {
        let root = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        fs::write(outside.path().join("secret.rs"), "").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("link")).unwrap();
        let roots = WorkspaceRoots::from_paths(&[root.path().to_path_buf()]).unwrap();

        let result = roots
            .validate_blocking(&client_path(root.path().join("link/secret.rs")))
            .map(crate::bridge::WorkspacePath::into_path_buf);

        assert_matches!(result, Err(Error::PathOutsideWorkspace(_)));
    }

    /// Regression guard: `prepare_gated_document`'s `&str` overload (used by
    /// `handle_hover` and nearly every other gated handler) must still
    /// reject an out-of-workspace path end-to-end, i.e.
    /// `resolve_validated_client_for_file` must validate independently
    /// rather than ever delegating to the `&Path` overload (whose
    /// `resolve_validated_client_for_path` sibling trusts its caller to have
    /// already validated and does not check workspace roots itself). Pins
    /// down a near-miss caught during the #423/#425 refactor, where
    /// `prepare_gated_document` briefly delegated through the `&Path`
    /// overload and would have silently skipped this check for every
    /// `&str`-based handler.
    #[tokio::test]
    async fn test_handle_hover_blocked_when_path_outside_workspace() {
        let workspace_dir = TempDir::new().unwrap();
        let outside_dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, _server) = translator_with_capabilities(
            &workspace_dir,
            &server_id,
            lsp_types::ServerCapabilities {
                hover_provider: Some(lsp_types::HoverProvider::Bool(true)),
                ..Default::default()
            },
        );

        let outside_path = outside_dir.path().join("outside.rs");
        fs::write(&outside_path, "fn outside() {}").unwrap();

        let result = translator
            .handle_hover(
                client_path(outside_path.to_string_lossy().into_owned()),
                pos(1, 1),
            )
            .await;

        assert_matches!(result, Err(Error::PathOutsideWorkspace(_)));
    }

    #[tokio::test]
    async fn test_parse_file_uri_invalid_scheme() {
        let translator = Translator::builder().build();
        let uri: lsp_types::Uri = lsp_types::Uri::from("http://example.com/file.rs");
        let result = translator.parse_file_uri(&uri).await;
        let Err(error @ Error::NotFileUri(_)) = result else {
            panic!("expected NotFileUri, got {result:?}");
        };
        assert_eq!(
            error.to_string(),
            "invalid tool parameters: Invalid URI, expected an absolute file:// URI but got: http://example.com/file.rs"
        );
    }

    #[tokio::test]
    async fn test_parse_file_uri_valid_scheme() {
        let translator = Translator::builder();
        let temp_dir = TempDir::new().unwrap();
        let translator = translator
            .with_workspace_roots(
                WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap(),
            )
            .build();
        let test_file = temp_dir.path().join("test.rs");
        fs::write(&test_file, "fn main() {}").unwrap();

        // Use url crate for cross-platform file URI creation
        let file_url = Url::from_file_path(&test_file).unwrap();
        let uri: lsp_types::Uri = lsp_types::Uri::from(file_url.as_str());
        let result = translator.parse_file_uri(&uri).await;
        assert!(result.is_ok());
    }

    /// #411 regression: a raw-sliced (non-decoded) URI keeps `%20`/`%C3%A9`
    /// literally in the path, so `canonicalize()` fails with `ENOENT` for
    /// any file whose path contains a space or a non-ASCII character, even
    /// though the file exists. `parse_file_uri` must percent-decode first.
    #[tokio::test]
    async fn test_parse_file_uri_percent_decodes_space_and_non_ascii() {
        let translator = Translator::builder();
        let temp_dir = TempDir::new().unwrap();
        let translator = translator
            .with_workspace_roots(
                WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap(),
            )
            .build();
        let test_file = temp_dir.path().join("my file café.rs");
        fs::write(&test_file, "fn main() {}").unwrap();

        let file_url = Url::from_file_path(&test_file).unwrap();
        assert!(
            file_url.as_str().contains("%20"),
            "test fixture must exercise percent-encoding"
        );
        let uri: lsp_types::Uri = lsp_types::Uri::from(file_url.as_str());
        let result = translator.parse_file_uri(&uri).await.unwrap();
        assert_eq!(result.as_path(), dunce::canonicalize(&test_file).unwrap());
    }

    /// #411: an authority-bearing `file://` URI (e.g. `file://host/path`)
    /// must be rejected, not silently resolved to a path relative to the
    /// process's cwd -- see `uri_to_path`'s authority check.
    #[tokio::test]
    async fn test_parse_file_uri_rejects_authority() {
        let translator = Translator::builder().build();
        let uri: lsp_types::Uri = lsp_types::Uri::from("file://host/some/path.rs");
        let result = translator.parse_file_uri(&uri).await;
        assert_matches!(result, Err(Error::NotFileUri(_)));
    }

    #[test]
    fn test_client_for_file_uses_custom_extension() {
        let temp_dir = TempDir::new().unwrap();
        let test_file = temp_dir.path().join("script.nu");
        fs::write(&test_file, "echo hello").unwrap();

        let mut extension_map = HashMap::new();
        extension_map.insert(
            FileExtension::from_static("nu"),
            LanguageId::from_static("nushell"),
        );

        let translator = Translator::builder().with_extensions(extension_map).build();

        let result = translator.client_for_file(&test_file, ToolKind::Hover);

        assert!(result.is_err());
        if let Err(Error::NoServerForLanguage { language, file, .. }) = result {
            assert_eq!(language, "nushell");
            assert_eq!(file, FileKey::Extension(FileExtension::from_static("nu")));
        } else {
            panic!("Expected NoServerForLanguage(nushell) error");
        }
    }

    #[test]
    fn test_client_for_file_reports_an_extensionless_name() {
        let mut language_map = LanguageMap::default();
        language_map.insert(
            crate::config::PatternTarget::Name(crate::config::FileName::from_static("Makefile")),
            LanguageId::from_static("make"),
        );
        let translator = Translator::builder().with_extensions(language_map).build();

        let result = translator.client_for_file(Path::new("/ws/Makefile"), ToolKind::Hover);
        assert_matches!(
            result,
            Err(Error::NoServerForLanguage { language, .. }) if language == "make"
        );

        let result = translator.client_for_file(Path::new("/ws/Dockerfile"), ToolKind::Hover);
        assert_matches!(
            result,
            Err(Error::NoServerForLanguage { file: FileKey::Name(name), .. }) if name == "Dockerfile"
        );
    }

    #[test]
    fn test_client_for_file_falls_back_to_default() {
        let temp_dir = TempDir::new().unwrap();
        let test_file = temp_dir.path().join("unknown.xyz");
        fs::write(&test_file, "content").unwrap();

        let mut extension_map = HashMap::new();
        extension_map.insert(
            FileExtension::from_static("rs"),
            LanguageId::from_static("rust"),
        );

        let translator = Translator::builder()
            .with_extensions(extension_map)
            .with_file_patterns([FilePattern::from_static("**/*.rs")])
            .build();

        let result = translator.client_for_file(&test_file, ToolKind::Hover);

        assert!(result.is_err());
        if let Err(Error::NoServerForLanguage {
            language,
            file,
            patterns,
        }) = result
        {
            assert_eq!(language, "plaintext");
            assert_eq!(file, FileKey::Extension(FileExtension::from_static("xyz")));
            assert_eq!(&*patterns, [FilePattern::from_static("**/*.rs")]);
        } else {
            panic!("Expected NoServerForLanguage(plaintext) error");
        }
    }

    #[test]
    fn test_client_for_file_routes_tsx_to_typescript_server() {
        let temp_dir = TempDir::new().unwrap();
        let test_file = temp_dir.path().join("component.tsx");
        fs::write(&test_file, "export const Component = () => <div />").unwrap();

        let mut extension_map = HashMap::new();
        extension_map.insert(
            FileExtension::from_static("tsx"),
            LanguageId::from_static("typescriptreact"),
        );

        let translator = Translator::builder()
            .with_extensions(extension_map)
            .with_router(ToolRouter::catch_all([(
                ServerId::from_static("typescript"),
                LanguageId::from_static("typescript"),
            )]))
            .build();
        translator.register_client(
            ServerId::from_static("typescript"),
            LspClient::new(crate::config::LspServerConfig::typescript()),
        );

        let (_id, client) = translator
            .client_for_file(&test_file, ToolKind::Hover)
            .unwrap();
        assert_eq!(client.language_id(), "typescript");
    }

    #[test]
    fn test_client_for_file_prefers_exact_react_server() {
        let temp_dir = TempDir::new().unwrap();
        let test_file = temp_dir.path().join("component.tsx");
        fs::write(&test_file, "export const Component = () => <div />").unwrap();

        let mut extension_map = HashMap::new();
        extension_map.insert(
            FileExtension::from_static("tsx"),
            LanguageId::from_static("typescriptreact"),
        );

        let typescript_react_config = crate::config::LspServerConfig {
            language_id: LanguageId::from_static("typescriptreact"),
            command: ServerCommand::from_static("typescript-language-server").into(),
            args: crate::config::ServerArgs::try_from(vec!["--stdio".to_string()]).unwrap(),
            env: crate::config::ServerEnv::default(),
            file_patterns: vec![FilePattern::from_static("**/*.tsx")],
            initialization_options: None,
            settings: None,
            timeout_seconds: TimeoutSecs::new(30).unwrap(),
            request_timeout_seconds: TimeoutSecs::new(30).unwrap(),
            heuristics: None,
            name: None,
            handles: None,
            indexing: crate::bridge::IndexingPolicy::Auto,
            start: crate::config::StartPolicy::Eager,
            idle_stop_seconds: None,
            client_file_watching: None,
            root_uri: crate::config::RootUri::Workspace,
        };

        let translator = Translator::builder()
            .with_extensions(extension_map)
            .with_router(ToolRouter::catch_all([
                (
                    ServerId::from_static("typescript"),
                    LanguageId::from_static("typescript"),
                ),
                (
                    ServerId::from_static("typescriptreact"),
                    LanguageId::from_static("typescriptreact"),
                ),
            ]))
            .build();
        translator.register_client(
            ServerId::from_static("typescript"),
            LspClient::new(crate::config::LspServerConfig::typescript()),
        );
        translator.register_client(
            ServerId::from(LanguageId::from_static("typescriptreact")),
            LspClient::new(typescript_react_config),
        );

        let (_id, client) = translator
            .client_for_file(&test_file, ToolKind::Hover)
            .unwrap();
        assert_eq!(client.language_id(), "typescriptreact");
    }

    /// #359: a registered server's route id stays resolvable (it is what the
    /// push-degraded flag is keyed on) across a respawn, which swaps the
    /// client behind the id without unregistering it.
    #[test]
    fn test_diagnostics_route_for_path_live_when_registered() {
        let id = ServerId::from_static("rust");
        let translator = Translator::builder()
            .with_extensions(test_extensions())
            .with_router(ToolRouter::catch_all([(
                id.clone(),
                LanguageId::from_static("rust"),
            )]))
            .build();
        translator.register_client(
            id.clone(),
            LspClient::new(crate::config::LspServerConfig::rust_analyzer()),
        );

        let route = translator.diagnostics_route_for_path(Path::new("/ws/main.rs"));

        assert_matches!(&route, DiagnosticsRoute::Live(live) if *live == id,
            "{route:?}"
        );
        assert_eq!(route.server_id(), Some(&id));
        assert_eq!(route.into_read_result().unwrap(), Some(id));
    }

    /// A routed server that is expected but not yet registered reads as
    /// retryable "still starting", not as an empty cache.
    #[test]
    fn test_diagnostics_route_for_path_initializing_while_expected() {
        let id = ServerId::from_static("rust");
        let translator = Translator::builder()
            .with_extensions(test_extensions())
            .with_router(ToolRouter::catch_all([(
                id.clone(),
                LanguageId::from_static("rust"),
            )]))
            .build();
        translator.set_expected_servers(HashSet::from([id.clone()]));

        let route = translator.diagnostics_route_for_path(Path::new("/ws/main.rs"));

        assert_matches!(&route, DiagnosticsRoute::Initializing(i) if *i == id,
            "{route:?}"
        );
        assert_eq!(route.server_id(), Some(&id));
        let err = route.into_read_result().unwrap_err();
        assert_matches!(&err, Error::ServerInitializing { server_id } if *server_id == id,
            "{err:?}"
        );
    }

    /// #535: a server that failed to start is reported, not read as empty.
    #[test]
    fn test_diagnostics_route_for_path_failed_to_start() {
        let id = ServerId::from_static("rust");
        let translator = Translator::builder()
            .with_extensions(test_extensions())
            .with_router(ToolRouter::catch_all([(
                id.clone(),
                LanguageId::from_static("rust"),
            )]))
            .build();
        translator.record_startup_failures(&[not_found_failure(&id, "rust", "rust-analyzer")]);
        translator.rebind_router(&HashSet::new());
        translator.clear_expected_servers();

        let route = translator.diagnostics_route_for_path(Path::new("/ws/main.rs"));

        assert!(route.is_failed(), "{route:?}");
        assert_eq!(route.server_id(), None);
        let err = route.into_read_result().unwrap_err();
        assert_matches!(&err, Error::ServerFailedToStart(f) if f.server_id == id,
            "{err:?}"
        );
    }

    /// A language with no configured route is unrouted, and the failure of an
    /// unrelated language's server does not leak into it.
    #[test]
    fn test_diagnostics_route_for_path_unrouted_reads_empty() {
        let id = ServerId::from_static("rust");
        let translator = Translator::builder()
            .with_extensions(test_extensions())
            .with_router(ToolRouter::catch_all([(
                id.clone(),
                LanguageId::from_static("rust"),
            )]))
            .build();
        translator.record_startup_failures(&[not_found_failure(&id, "rust", "rust-analyzer")]);
        translator.rebind_router(&HashSet::new());
        translator.clear_expected_servers();

        let route = translator.diagnostics_route_for_path(Path::new("/ws/script.py"));

        assert_matches!(route, DiagnosticsRoute::Unrouted, "{route:?}");
        assert_eq!(route.into_read_result().unwrap(), None);
    }

    /// A router entry naming a server that is neither registered nor expected
    /// is logged and treated as unrouted.
    #[test]
    fn test_diagnostics_route_for_path_dangling_is_unrouted() {
        let id = ServerId::from_static("rust");
        let translator = Translator::builder()
            .with_extensions(test_extensions())
            .with_router(ToolRouter::catch_all([(
                id,
                LanguageId::from_static("rust"),
            )]))
            .build();

        let route = translator.diagnostics_route_for_path(Path::new("/ws/main.rs"));

        assert_matches!(route, DiagnosticsRoute::Unrouted, "{route:?}");
    }

    /// A live catch-all the router was rebound to beats a failed explicit
    /// server, as for `client_for_file`.
    #[tokio::test]
    async fn test_diagnostics_route_for_path_live_catch_all_wins_over_failed_explicit_server() {
        let configs = [
            router_config("rust", "diag-only", Some(vec![ToolKind::Diagnostics])),
            router_config("rust", "catch-all", None),
        ];
        let router = ToolRouter::from_configs(configs.iter()).unwrap();
        let failed_id = ServerId::from_static("diag-only");
        let live_id = ServerId::from_static("catch-all");
        let translator = Translator::builder()
            .with_extensions(test_extensions())
            .with_router(router)
            .build();
        let (client, _server) = fake_lsp_client();
        translator.register_client(live_id.clone(), client);
        translator.record_startup_failures(&[not_found_failure(&failed_id, "rust", "sh")]);
        translator.rebind_router(&HashSet::from([live_id.clone()]));
        translator.clear_expected_servers();

        let route = translator.diagnostics_route_for_path(Path::new("/ws/main.rs"));

        assert_matches!(&route, DiagnosticsRoute::Live(id) if *id == live_id,
            "{route:?}"
        );
    }

    /// The failure is found through the React base language, like routing.
    #[test]
    fn test_diagnostics_route_for_path_reports_failure_through_react_base_language() {
        let id = ServerId::from_static("typescript");
        let translator = Translator::builder()
            .with_extensions(test_extensions())
            .with_router(ToolRouter::catch_all([(
                id.clone(),
                LanguageId::from_static("typescript"),
            )]))
            .build();
        translator.record_startup_failures(&[not_found_failure(
            &id,
            "typescript",
            "typescript-language-server",
        )]);
        translator.rebind_router(&HashSet::new());
        translator.clear_expected_servers();

        let route = translator.diagnostics_route_for_path(Path::new("/ws/app.tsx"));

        assert_matches!(&route, DiagnosticsRoute::FailedToStart(f) if f.server_id == id,
            "{route:?}"
        );
    }

    /// A failed server whose route excludes diagnostics is not the diagnostics
    /// route, so its failure must not surface for diagnostics reads.
    #[test]
    fn test_diagnostics_route_for_path_ignores_failure_of_server_without_diagnostics_route() {
        let configs = [router_config(
            "rust",
            "hover-only",
            Some(vec![ToolKind::Hover]),
        )];
        let router = ToolRouter::from_configs(configs.iter()).unwrap();
        let failed = ServerId::from_static("hover-only");
        let translator = Translator::builder()
            .with_extensions(test_extensions())
            .with_router(router)
            .build();
        translator.record_startup_failures(&[not_found_failure(&failed, "rust", "sh")]);
        translator.rebind_router(&HashSet::new());
        translator.clear_expected_servers();

        let route = translator.diagnostics_route_for_path(Path::new("/ws/main.rs"));

        assert_matches!(route, DiagnosticsRoute::Unrouted, "{route:?}");
    }

    /// The live pull path (`get_diagnostics`) also reports the failure.
    #[tokio::test]
    async fn test_handle_diagnostics_reports_failed_server_start() {
        let dir = TempDir::new().unwrap();
        let file = dunce::canonicalize(dir.path()).unwrap().join("main.rs");
        fs::write(&file, "fn main() {}").unwrap();
        let id = ServerId::from_static("rust");
        let translator = Translator::builder()
            .with_extensions(test_extensions())
            .with_router(ToolRouter::catch_all([(
                id.clone(),
                LanguageId::from_static("rust"),
            )]))
            .with_workspace_roots(WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap())
            .build();
        translator.record_startup_failures(&[not_found_failure(&id, "rust", "sh")]);
        translator.rebind_router(&HashSet::new());
        translator.clear_expected_servers();
        let cache = Mutex::new(crate::bridge::NotificationCache::new());

        let err = translator
            .handle_diagnostics(
                client_path(file.to_string_lossy().into_owned()),
                ResultContext::None,
                &cache,
            )
            .await
            .unwrap_err();

        assert_matches!(&err, Error::ServerFailedToStart(f) if f.server_id == id,
            "got {err:?}"
        );
    }

    /// `dir/real` (the canonical root) with `dir/alias` symlinked to it, and
    /// roots admitting both spellings.
    #[cfg(unix)]
    struct AliasFixture {
        dir: TempDir,
        real: PathBuf,
        alias: PathBuf,
        roots: WorkspaceRoots,
    }

    #[cfg(unix)]
    fn alias_fixture() -> AliasFixture {
        let dir = TempDir::new().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let roots = WorkspaceRoots::from_paths(std::slice::from_ref(&alias)).unwrap();
        AliasFixture {
            dir,
            real,
            alias,
            roots,
        }
    }

    #[test]
    fn test_client_for_file_routes_jsx_to_javascript_server() {
        let temp_dir = TempDir::new().unwrap();
        let test_file = temp_dir.path().join("component.jsx");
        fs::write(&test_file, "export const Component = () => <div />").unwrap();

        let mut extension_map = HashMap::new();
        extension_map.insert(
            FileExtension::from_static("jsx"),
            LanguageId::from_static("javascriptreact"),
        );

        let javascript_config = crate::config::LspServerConfig {
            language_id: LanguageId::from_static("javascript"),
            command: ServerCommand::from_static("typescript-language-server").into(),
            args: crate::config::ServerArgs::try_from(vec!["--stdio".to_string()]).unwrap(),
            env: crate::config::ServerEnv::default(),
            file_patterns: vec![
                FilePattern::from_static("**/*.js"),
                FilePattern::from_static("**/*.jsx"),
            ],
            initialization_options: None,
            settings: None,
            timeout_seconds: TimeoutSecs::new(30).unwrap(),
            request_timeout_seconds: TimeoutSecs::new(30).unwrap(),
            heuristics: None,
            name: None,
            handles: None,
            indexing: crate::bridge::IndexingPolicy::Auto,
            start: crate::config::StartPolicy::Eager,
            idle_stop_seconds: None,
            client_file_watching: None,
            root_uri: crate::config::RootUri::Workspace,
        };
        let translator = Translator::builder()
            .with_extensions(extension_map)
            .with_router(ToolRouter::catch_all([(
                ServerId::from_static("javascript"),
                LanguageId::from_static("javascript"),
            )]))
            .build();
        translator.register_client(
            ServerId::from_static("javascript"),
            LspClient::new(javascript_config),
        );

        let (_id, client) = translator
            .client_for_file(&test_file, ToolKind::Hover)
            .unwrap();
        assert_eq!(client.language_id(), "javascript");
    }

    #[tokio::test]
    async fn test_serve_initializes_translator_with_extensions() {
        use crate::config::{LanguageExtensionMapping, WorkspaceConfig};

        let language_extensions = vec![
            LanguageExtensionMapping {
                extensions: vec![FileExtension::from_static("nu")],
                language_id: LanguageId::from_static("nushell"),
            },
            LanguageExtensionMapping {
                extensions: vec![FileExtension::from_static("rs")],
                language_id: LanguageId::from_static("rust"),
            },
        ];

        let config = crate::config::ServerConfig {
            mcp: crate::config::McpConfig::default(),
            workspace: WorkspaceConfig {
                roots: vec![crate::config::ConfiguredRoot::new("/tmp/test-workspace").unwrap()],
                position_encodings: PositionEncodings::DEFAULT,
                language_extensions: language_extensions.clone(),
                heuristics_max_depth: SearchDepth::DEFAULT,
                max_documents: DocumentLimit::DEFAULT,
                max_file_size: SizeLimit::DEFAULT,
                indexing_ready_timeout_seconds: IndexingReadyTimeoutSecs::DEFAULT,
                max_concurrent_server_starts: crate::config::ServerStartConcurrency::DEFAULT,
            },
            lsp_servers: vec![],
            project_config_status: crate::ProjectConfigStatus::NotIgnored,
            workspace_trust: crate::config::WorkspaceTrust::default(),
        };

        let language_map = config.build_effective_language_map();
        assert_eq!(language_map.detect(Path::new("a.nu")), "nushell");
        assert_eq!(language_map.detect(Path::new("a.rs")), "rust");

        // serve() starts in protocol-only mode when no LSP servers are configured;
        // it may return a transport error but must not report a startup failure.
        let result = crate::serve(config).await;
        if let Err(ref err) = result {
            assert!(
                !matches!(err, crate::error::Error::AllServersFailedToInit { .. }),
                "serve() must not report init failures for empty lsp_servers config"
            );
        }
    }

    #[tokio::test]
    async fn test_concurrent_handlers_on_different_files_do_not_serialize() {
        // Before the fix, Translator was shared as Arc<Mutex<Translator>>, so
        // handling one LSP request held that lock across the `.await` on the
        // response -- blocking every other tool call, even for a completely
        // different file and language server, until the first request
        // completed or timed out (up to 30s). With interior mutability, a
        // concurrent call for a different file must complete without waiting
        // on an unrelated in-flight request.
        let dir = TempDir::new().unwrap();
        let mut extensions = HashMap::new();
        extensions.insert(
            FileExtension::from_static("aa"),
            LanguageId::from_static("lang_a"),
        );
        extensions.insert(
            FileExtension::from_static("bb"),
            LanguageId::from_static("lang_b"),
        );

        let translator = Translator::builder()
            .with_extensions(extensions)
            .with_router(ToolRouter::catch_all([
                (
                    ServerId::from_static("lang_a"),
                    LanguageId::from_static("lang_a"),
                ),
                (
                    ServerId::from_static("lang_b"),
                    LanguageId::from_static("lang_b"),
                ),
            ]))
            .with_workspace_roots(WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap())
            .build();

        let (client_a, mut server_a) = fake_lsp_client();
        let (client_b, mut server_b) = fake_lsp_client();
        translator.register_client(ServerId::from_static("lang_a"), client_a);
        translator.register_client(ServerId::from_static("lang_b"), client_b);

        let path_a = dir.path().join("file.aa");
        let path_b = dir.path().join("file.bb");
        fs::write(&path_a, "content a").unwrap();
        fs::write(&path_b, "content b").unwrap();

        // `server_a` is never given a response, simulating a slow server. If
        // any translator-held lock still spanned the LSP round trip, this
        // task blocking forever would also block the "fast" call below.
        let slow = {
            let translator = Arc::clone(&translator);
            let path = path_a.to_string_lossy().to_string();
            tokio::spawn(async move {
                translator
                    .handle_hover(client_path(path), Position::at(1, 1))
                    .await
            })
        };

        // Wait for the slow task to actually reach its LSP request (i.e. the
        // request bytes were written to the wire) before treating it as
        // "in-flight", so the test doesn't race the spawned task's startup.
        let mut wire_a = BufReader::new(&mut server_a.write_stdout);
        let opened_a = read_framed_message(&mut wire_a).await;
        assert_eq!(opened_a["method"], "textDocument/didOpen");
        let hover_request_a = read_framed_message(&mut wire_a).await;
        assert_eq!(hover_request_a["method"], "textDocument/hover");

        // The fast path: a concurrent call for a different file/server.
        let fast = {
            let translator = Arc::clone(&translator);
            let path = path_b.to_string_lossy().to_string();
            tokio::spawn(async move {
                translator
                    .handle_hover(client_path(path), Position::at(1, 1))
                    .await
            })
        };

        let mut wire_b = BufReader::new(&mut server_b.write_stdout);
        let opened_b = read_framed_message(&mut wire_b).await;
        assert_eq!(opened_b["method"], "textDocument/didOpen");
        let hover_request_b = read_framed_message(&mut wire_b).await;
        assert_eq!(hover_request_b["method"], "textDocument/hover");
        write_response(
            &mut server_b.read_half_stdin,
            &hover_request_b["id"],
            JsonValue::Null,
        )
        .await;

        let fast_result = timeout(Duration::from_secs(2), fast)
            .await
            .expect("fast call must not be blocked by the slow in-flight request")
            .unwrap();
        assert!(fast_result.is_ok());

        assert!(
            !slow.is_finished(),
            "slow call should still be waiting on its (never-sent) response"
        );
        slow.abort();
    }

    #[tokio::test]
    async fn test_concurrent_ensure_open_same_path_sends_single_did_open() {
        // Regression test: concurrent handler calls for the SAME path must
        // serialize on that path's `ensure_open` lock (see `DocumentTracker::lock_path`)
        // so they can't both observe "not open yet" and both send didOpen.
        let dir = TempDir::new().unwrap();
        let mut extensions = HashMap::new();
        extensions.insert(
            FileExtension::from_static("aa"),
            LanguageId::from_static("lang_a"),
        );

        let translator = Translator::builder()
            .with_extensions(extensions)
            .with_router(ToolRouter::catch_all([(
                ServerId::from_static("lang_a"),
                LanguageId::from_static("lang_a"),
            )]))
            .with_workspace_roots(WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap())
            .build();

        let (client, mut server) = fake_lsp_client();
        translator.register_client(ServerId::from_static("lang_a"), client);

        let path = dir.path().join("file.aa");
        fs::write(&path, "content").unwrap();

        let concurrent_calls = 4;

        let path_str = path.to_string_lossy().to_string();

        let handles: Vec<_> = (0..concurrent_calls)
            .map(|_| {
                let translator = Arc::clone(&translator);
                let path_str = path_str.clone();
                tokio::spawn(async move {
                    translator
                        .handle_hover(client_path(path_str), Position::at(1, 1))
                        .await
                })
            })
            .collect();

        let mut wire = BufReader::new(&mut server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");

        for _ in 0..concurrent_calls {
            let request = read_framed_message(&mut wire).await;
            assert_eq!(
                request["method"], "textDocument/hover",
                "no second didOpen must appear ahead of the hover requests"
            );
            write_response(&mut server.read_half_stdin, &request["id"], JsonValue::Null).await;
        }

        for handle in handles {
            let result = timeout(Duration::from_secs(2), handle)
                .await
                .expect("handler call should not hang")
                .unwrap();
            assert!(result.is_ok());
        }
    }

    /// Translator routing `.aa` files to one fake server, tracking at most one
    /// document so a second open must evict or be refused.
    fn single_document_translator(dir: &TempDir) -> (Arc<Translator>, crate::test_lsp::FakeServer) {
        single_server_translator(dir, DocumentLimit::new(1))
    }

    /// As [`single_document_translator`], tracking up to `max_documents`.
    fn single_server_translator(
        dir: &TempDir,
        max_documents: DocumentLimit,
    ) -> (Arc<Translator>, crate::test_lsp::FakeServer) {
        use crate::bridge::state::ResourceLimits;

        let mut extensions = HashMap::new();
        extensions.insert(
            FileExtension::from_static("aa"),
            LanguageId::from_static("lang_a"),
        );

        let translator = Translator::builder()
            .with_extensions(extensions)
            .with_router(ToolRouter::catch_all([(
                ServerId::from_static("lang_a"),
                LanguageId::from_static("lang_a"),
            )]))
            .with_resource_limits(ResourceLimits {
                max_documents,
                max_file_size: SizeLimit::UNLIMITED,
            })
            .with_workspace_roots(WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap())
            .build();

        let (client, server) = fake_lsp_client();
        translator.register_client(ServerId::from_static("lang_a"), client);
        (translator, server)
    }

    /// #515: a close that fails for one server must not stop the other
    /// server's close, and the failed debt is dropped, not re-owed.
    #[tokio::test]
    async fn test_flush_pending_closes_drops_failed_servers_debt() {
        let dir = TempDir::new().unwrap();
        let (translator, mut server_a) = single_document_translator(&dir);
        let (client_d, _server_d) = fake_lsp_client();

        let tracker = &translator.document_tracker;
        let path = dir.path().join("p.aa");
        std::fs::write(&path, "p").unwrap();
        let other = dir.path().join("q.aa");
        std::fs::write(&other, "q").unwrap();
        let client_a = lock_std(&translator.servers)
            .client(&ServerId::from_static("lang_a"))
            .unwrap();
        tracker
            .ensure_open_for_test(&path, &ServerId::from_static("lang_a"), &client_a)
            .await
            .unwrap();
        tracker
            .ensure_open_for_test(&path, &ServerId::from_static("lang_d"), &client_d)
            .await
            .unwrap();
        tracker
            .ensure_open_for_test(&other, &ServerId::from_static("lang_a"), &client_a)
            .await
            .unwrap();

        translator.register_client(ServerId::from_static("lang_d"), client_d.clone());
        client_d.shutdown().await.unwrap();

        translator.flush_pending_closes().await;

        let mut wire = tokio::io::BufReader::new(&mut server_a.write_stdout);
        for method in [
            "textDocument/didOpen",
            "textDocument/didOpen",
            "textDocument/didClose",
        ] {
            assert_eq!(read_framed_message(&mut wire).await["method"], method);
        }
        assert!(
            tracker.pending_close_paths().is_empty(),
            "a failed close is dropped, not re-owed"
        );
    }

    /// #687 FR-027: a flush abandoned while it waits on one server leaves
    /// every close it did not deliver owed, and none it delivered.
    #[tokio::test(start_paused = true)]
    async fn test_flush_pending_closes_dropped_midway_keeps_undelivered_closes_owed() {
        let dir = TempDir::new().unwrap();
        let (translator, mut server_a) = single_document_translator(&dir);
        let (client_d, _probe_d) =
            LspClient::with_command_channel(crate::config::LspServerConfig::rust_analyzer(), 2);
        let (a, d) = (
            ServerId::from_static("lang_a"),
            ServerId::from_static("lang_d"),
        );

        let tracker = &translator.document_tracker;
        let path = dir.path().join("p.aa");
        std::fs::write(&path, "p").unwrap();
        let other = dir.path().join("q.aa");
        std::fs::write(&other, "q").unwrap();
        let client_a = lock_std(&translator.servers).client(&a).unwrap();
        tracker
            .ensure_open_for_test(&path, &a, &client_a)
            .await
            .unwrap();
        tracker
            .ensure_open_for_test(&path, &d, &client_d)
            .await
            .unwrap();
        tracker
            .ensure_open_for_test(&other, &a, &client_a)
            .await
            .unwrap();
        translator.register_client(d.clone(), client_d.clone());
        client_d
            .notify("test/fill", serde_json::json!({}))
            .await
            .unwrap();

        {
            let flush = translator.flush_pending_closes();
            let mut flush = std::pin::pin!(flush);
            assert!(futures::poll!(flush.as_mut()).is_pending());
        }

        let mut wire = tokio::io::BufReader::with_capacity(1, &mut server_a.write_stdout);
        for method in ["textDocument/didOpen", "textDocument/didOpen"] {
            assert_eq!(read_framed_message(&mut wire).await["method"], method);
        }
        let a_close_delivered =
            tokio::time::timeout(Duration::from_millis(100), read_framed_message(&mut wire))
                .await
                .is_ok();
        let owed: Vec<ServerId> = tracker
            .try_claim_pending_close(&path)
            .unwrap()
            .servers()
            .cloned()
            .collect();
        assert!(
            owed.contains(&d),
            "the close nobody delivered must stay owed"
        );
        assert_eq!(
            owed.contains(&a),
            !a_close_delivered,
            "a close is owed exactly when it was not delivered: {owed:?}"
        );
    }

    /// #495: once `DocumentTracker::open`'s LRU eviction reclaims a document
    /// to make room under `max_documents`, `prepare_document` must notify
    /// that document's server with `textDocument/didClose` -- `DocumentTracker`
    /// itself has no `LspClient` access to do this, so it's `Translator`'s
    /// job (`flush_pending_closes`) once `ensure_open` returns.
    #[tokio::test]
    async fn test_prepare_document_sends_didclose_for_evicted_document() {
        let dir = TempDir::new().unwrap();
        let (translator, mut server) = single_document_translator(&dir);

        let path_a = dir.path().join("a.aa");
        fs::write(&path_a, "content a").unwrap();
        let path_b = dir.path().join("b.aa");
        fs::write(&path_b, "content b").unwrap();

        drop(
            translator
                .prepare_document(
                    &client_path(path_a.to_string_lossy().into_owned()),
                    ToolKind::Hover,
                )
                .await
                .unwrap(),
        );

        let mut wire = BufReader::new(&mut server.write_stdout);
        let opened_a = read_framed_message(&mut wire).await;
        assert_eq!(opened_a["method"], "textDocument/didOpen");

        drop(
            translator
                .prepare_document(
                    &client_path(path_b.to_string_lossy().into_owned()),
                    ToolKind::Hover,
                )
                .await
                .unwrap(),
        );

        let opened_b = read_framed_message(&mut wire).await;
        assert_eq!(opened_b["method"], "textDocument/didOpen");
        let closed_a = read_framed_message(&mut wire).await;
        assert_eq!(
            closed_a["method"], "textDocument/didClose",
            "evicting `a` to make room for `b` under max_documents: 1 must notify its server"
        );
        assert_eq!(
            closed_a["params"]["textDocument"]["uri"], opened_a["params"]["textDocument"]["uri"],
            "the didClose must name the evicted document, not the newly opened one"
        );
    }

    /// #503: a handler still holding its `PreparedDocument` (i.e. mid LSP
    /// round-trip) keeps that document out of eviction, so a concurrent
    /// `prepare_document` for another path at `max_documents: 1` fails with
    /// `DocumentLimitExceeded` instead of evicting it; once the first
    /// `PreparedDocument` drops, the second path opens and evicts the first.
    #[tokio::test]
    async fn test_prepared_document_blocks_eviction_until_dropped() {
        let dir = TempDir::new().unwrap();
        let (translator, _server) = single_document_translator(&dir);

        let path_a = dir.path().join("a.aa");
        fs::write(&path_a, "content a").unwrap();
        let path_b = dir.path().join("b.aa");
        fs::write(&path_b, "content b").unwrap();

        let doc_a = translator
            .prepare_document(
                &client_path(path_a.to_string_lossy().into_owned()),
                ToolKind::Hover,
            )
            .await
            .unwrap();

        let err = translator
            .prepare_document(
                &client_path(path_b.to_string_lossy().into_owned()),
                ToolKind::Hover,
            )
            .await
            .unwrap_err();
        assert_matches!(err, Error::DocumentLimitExceeded { .. });

        drop(doc_a);
        drop(
            translator
                .prepare_document(
                    &client_path(path_b.to_string_lossy().into_owned()),
                    ToolKind::Hover,
                )
                .await
                .unwrap(),
        );
    }

    /// #503: two handlers holding the same path concurrently each own a
    /// guard; the path stays protected until the *second* one drops.
    #[tokio::test]
    async fn test_two_prepared_documents_on_same_path_are_refcounted() {
        let dir = TempDir::new().unwrap();
        let (translator, _server) = single_document_translator(&dir);

        let path_a = dir.path().join("a.aa");
        fs::write(&path_a, "content a").unwrap();
        let path_b = dir.path().join("b.aa");
        fs::write(&path_b, "content b").unwrap();
        let canonical_a = dunce::canonicalize(&path_a).unwrap();

        let first = translator
            .prepare_document(
                &client_path(path_a.to_string_lossy().into_owned()),
                ToolKind::Hover,
            )
            .await
            .unwrap();
        let second = translator
            .prepare_document(
                &client_path(path_a.to_string_lossy().into_owned()),
                ToolKind::Hover,
            )
            .await
            .unwrap();
        assert_eq!(translator.document_tracker.in_flight_count(&canonical_a), 2);

        drop(first);
        let err = translator
            .prepare_document(
                &client_path(path_b.to_string_lossy().into_owned()),
                ToolKind::Hover,
            )
            .await
            .unwrap_err();
        assert_matches!(err, Error::DocumentLimitExceeded { .. });

        drop(second);
        assert_eq!(translator.document_tracker.in_flight_count(&canonical_a), 0);
        drop(
            translator
                .prepare_document(
                    &client_path(path_b.to_string_lossy().into_owned()),
                    ToolKind::Hover,
                )
                .await
                .unwrap(),
        );
    }

    /// #503: when `ensure_open` fails, `prepare_document` returns the error
    /// without leaving the path marked in flight.
    #[tokio::test]
    async fn test_prepare_document_releases_in_flight_guard_when_ensure_open_fails() {
        let dir = TempDir::new().unwrap();
        let mut extensions = HashMap::new();
        extensions.insert(
            FileExtension::from_static("bb"),
            LanguageId::from_static("lang_b"),
        );

        let translator = Translator::builder()
            .with_extensions(extensions)
            .with_router(ToolRouter::catch_all([(
                ServerId::from_static("lang_b"),
                LanguageId::from_static("lang_b"),
            )]))
            .with_workspace_roots(WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap())
            .build();

        let (client, _server) = fake_lsp_client();
        translator.register_client(ServerId::from_static("lang_b"), client.clone());

        let path_b = dir.path().join("b.bb");
        fs::write(&path_b, "content b").unwrap();
        let canonical_b = dunce::canonicalize(&path_b).unwrap();

        client.shutdown().await.unwrap();
        let err = translator
            .prepare_document(
                &client_path(path_b.to_string_lossy().into_owned()),
                ToolKind::Hover,
            )
            .await
            .unwrap_err();

        assert_matches!(err, Error::ServerTerminated);
        assert_eq!(translator.document_tracker.in_flight_count(&canonical_b), 0);
    }

    /// #495 S5: even when `ensure_open` itself fails for the document being
    /// opened (here: its own `didOpen` notify fails), a `didClose` already
    /// queued for a *different* document evicted earlier in that same call
    /// must still be sent -- `prepare_document` must not lose it by
    /// returning early via `?` before flushing pending closes. Uses two
    /// separate servers (`lang_a` stays healthy, `lang_b`'s connection is
    /// broken) so the evicted document's own `didClose` delivery can be
    /// observed independently of the failure that aborts this call.
    #[tokio::test]
    async fn test_prepare_document_still_sends_didclose_when_ensure_open_itself_fails() {
        use crate::bridge::state::ResourceLimits;

        let dir = TempDir::new().unwrap();
        let mut extensions = HashMap::new();
        extensions.insert(
            FileExtension::from_static("aa"),
            LanguageId::from_static("lang_a"),
        );
        extensions.insert(
            FileExtension::from_static("bb"),
            LanguageId::from_static("lang_b"),
        );

        let translator = Translator::builder()
            .with_extensions(extensions)
            .with_router(ToolRouter::catch_all([
                (
                    ServerId::from_static("lang_a"),
                    LanguageId::from_static("lang_a"),
                ),
                (
                    ServerId::from_static("lang_b"),
                    LanguageId::from_static("lang_b"),
                ),
            ]))
            .with_resource_limits(ResourceLimits {
                max_documents: DocumentLimit::new(1),
                max_file_size: SizeLimit::UNLIMITED,
            })
            .with_workspace_roots(WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap())
            .build();

        let (client_a, mut server_a) = fake_lsp_client();
        translator.register_client(ServerId::from_static("lang_a"), client_a);
        let (client_b, _server_b) = fake_lsp_client();
        translator.register_client(ServerId::from_static("lang_b"), client_b.clone());

        let path_a = dir.path().join("a.aa");
        fs::write(&path_a, "content a").unwrap();
        let path_b = dir.path().join("b.bb");
        fs::write(&path_b, "content b").unwrap();

        drop(
            translator
                .prepare_document(
                    &client_path(path_a.to_string_lossy().into_owned()),
                    ToolKind::Hover,
                )
                .await
                .unwrap(),
        );

        let mut wire_a = BufReader::new(&mut server_a.write_stdout);
        let opened_a = read_framed_message(&mut wire_a).await;
        assert_eq!(opened_a["method"], "textDocument/didOpen");

        // Break only `lang_b`'s connection -- see
        // `test_first_open_self_heals_when_did_open_notify_fails` (state.rs)
        // for why shutting down a clone deterministically fails the next
        // `notify()` on any other clone of the same client.
        client_b.shutdown().await.unwrap();

        let err = translator
            .prepare_document(
                &client_path(path_b.to_string_lossy().into_owned()),
                ToolKind::Hover,
            )
            .await
            .unwrap_err();
        assert_matches!(err, Error::ServerTerminated);

        // `a` was evicted (LRU, to make room for `b`) before `b`'s own
        // notify failed, and its didClose must still have gone out on
        // `lang_a`'s still-healthy connection.
        let closed_a = read_framed_message(&mut wire_a).await;
        assert_eq!(closed_a["method"], "textDocument/didClose");
        assert_eq!(
            closed_a["params"]["textDocument"]["uri"],
            opened_a["params"]["textDocument"]["uri"]
        );
    }

    /// #174 §12's own headline dispatch scenario: "pyright/pylsp fixture --
    /// hover -> pyright, diagnostics -> pylsp, rename (unclaimed) ->
    /// `NoServerForTool`", exercised through `Translator`'s public handlers
    /// end to end rather than through `ToolRouter`'s unit tests alone.
    #[tokio::test]
    async fn test_dispatch_routes_hover_and_diagnostics_to_different_servers() {
        let dir = TempDir::new().unwrap();
        let mut extensions = HashMap::new();
        extensions.insert(
            FileExtension::from_static("py"),
            LanguageId::from_static("python"),
        );

        let pyright_id = ServerId::from_static("pyright");
        let pylsp_id = ServerId::from_static("pylsp");
        let pyright = LspServerConfig {
            language_id: LanguageId::from_static("python"),
            command: ServerCommand::from_static("pyright-langserver").into(),
            args: crate::config::ServerArgs::default(),
            env: crate::config::ServerEnv::default(),
            file_patterns: vec![],
            initialization_options: None,
            settings: None,
            timeout_seconds: TimeoutSecs::new(30).unwrap(),
            request_timeout_seconds: TimeoutSecs::new(30).unwrap(),
            heuristics: None,
            name: Some(ServerId::from_static("pyright")),
            handles: Some(ToolSet::single(ToolKind::Hover)),
            indexing: crate::bridge::IndexingPolicy::Auto,
            start: crate::config::StartPolicy::Eager,
            idle_stop_seconds: None,
            client_file_watching: None,
            root_uri: crate::config::RootUri::Workspace,
        };
        let pylsp = LspServerConfig {
            command: ServerCommand::from_static("pylsp").into(),
            name: Some(ServerId::from_static("pylsp")),
            handles: Some(ToolSet::single(ToolKind::Diagnostics)),
            ..pyright.clone()
        };
        let configs = vec![pyright, pylsp];
        let router = ToolRouter::from_configs(&configs).unwrap();

        let translator = Translator::builder()
            .with_extensions(extensions)
            .with_router(router)
            .with_workspace_roots(WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap())
            .build();

        let (client_pyright, mut server_pyright) = fake_lsp_client();
        let (client_pylsp, mut server_pylsp) = fake_lsp_client();
        translator.register_client(pyright_id, client_pyright);
        translator.register_client(pylsp_id, client_pylsp);

        let path = dir.path().join("main.py");
        fs::write(&path, "x = 1").unwrap();
        let file = client_path(&path);

        // rename is claimed by neither server -> NoServerForTool, checked
        // first so it can't be masked by either server's wire state.
        let rename_result = translator
            .handle_rename(
                file.clone(),
                pos(1, 1),
                crate::bridge::NewName::new("renamed").unwrap(),
            )
            .await;
        assert_matches!(
            rename_result,
            Err(Error::NoServerForTool {
                tool: ToolKind::Rename,
                ..
            }),
            "expected NoServerForTool for rename, got {rename_result:?}"
        );

        // hover must route to pyright: didOpen + hover request on its wire.
        let hover = {
            let translator = Arc::clone(&translator);
            let file = file.clone();
            tokio::spawn(async move { translator.handle_hover(file, pos(1, 1)).await })
        };
        let mut wire_pyright = BufReader::new(&mut server_pyright.write_stdout);
        let opened = read_framed_message(&mut wire_pyright).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let hover_request = read_framed_message(&mut wire_pyright).await;
        assert_eq!(hover_request["method"], "textDocument/hover");
        write_response(
            &mut server_pyright.read_half_stdin,
            &hover_request["id"],
            JsonValue::Null,
        )
        .await;
        hover
            .await
            .unwrap()
            .expect("hover routed to pyright must succeed");

        // diagnostics must route to pylsp, independently of pyright: its own
        // didOpen (a second server's first sync of the same path) followed
        // by the diagnostic request on pylsp's wire, never pyright's.
        let diagnostics = {
            let translator = Arc::clone(&translator);
            let notification_cache = Arc::new(Mutex::new(NotificationCache::new()));
            tokio::spawn(async move {
                translator
                    .handle_diagnostics(file, ResultContext::None, &notification_cache)
                    .await
            })
        };
        let mut wire_pylsp = BufReader::new(&mut server_pylsp.write_stdout);
        let opened = read_framed_message(&mut wire_pylsp).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let diag_request = read_framed_message(&mut wire_pylsp).await;
        assert_eq!(diag_request["method"], "textDocument/diagnostic");
        // Routing is proven by the request landing on pylsp's wire; abort
        // rather than crafting a well-formed DocumentDiagnosticReportResult.
        diagnostics.abort();
    }

    /// No `LspServer` registered for `server_id` (only a raw `LspClient`, as
    /// most tests in this module do) -- capability is unknown, so the gate
    /// must not block the request.
    #[test]
    fn test_require_capability_ok_when_server_not_registered() {
        let translator = Translator::builder().build();
        let result =
            translator.require_capability(&ServerId::from_static("rust"), Capability::Rename);
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_require_capability_ok_when_capability_present() {
        let translator = Translator::builder().build();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities {
            rename_provider: Some(lsp_types::RenameProvider::Bool(true)),
            ..Default::default()
        };
        translator.register_server(server_id.clone(), LspServer::new_for_test(caps));

        let result = translator.require_capability(&server_id, Capability::Rename);
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_require_capability_err_when_capability_absent() {
        let translator = Translator::builder().build();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities::default();
        translator.register_server(server_id.clone(), LspServer::new_for_test(caps));

        let result = translator.require_capability(&server_id, Capability::Rename);
        assert_matches!(
            result,
            Err(Error::CapabilityNotSupported {
                capability: Capability::Rename,
                ..
            })
        );
    }

    #[tokio::test]
    async fn test_handle_rename_blocked_when_capability_not_supported() {
        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, _server) = translator_with_capabilities(
            &dir,
            &server_id,
            lsp_types::ServerCapabilities::default(),
        );

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}").unwrap();

        let result = translator
            .handle_rename(
                client_path(path.to_string_lossy().into_owned()),
                Position::at(1, 1),
                crate::bridge::NewName::new("renamed").unwrap(),
            )
            .await;

        assert_matches!(
            result,
            Err(Error::CapabilityNotSupported {
                capability: Capability::Rename,
                ..
            })
        );
    }

    #[tokio::test]
    async fn test_handle_code_actions_blocked_when_capability_not_supported() {
        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, _server) = translator_with_capabilities(
            &dir,
            &server_id,
            lsp_types::ServerCapabilities::default(),
        );

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}").unwrap();

        let result = translator
            .handle_code_actions(
                client_path(path.to_string_lossy().into_owned()),
                bounded(Position::at(1, 1), Position::at(1, 5)),
                None,
            )
            .await;

        assert_matches!(
            result,
            Err(Error::CapabilityNotSupported {
                capability: Capability::CodeActions,
                ..
            })
        );
    }

    #[tokio::test]
    async fn test_handle_signature_help_blocked_when_capability_not_supported() {
        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, _server) = translator_with_capabilities(
            &dir,
            &server_id,
            lsp_types::ServerCapabilities::default(),
        );

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}").unwrap();

        let result = translator
            .handle_signature_help(
                client_path(path.to_string_lossy().into_owned()),
                Position::at(1, 1),
            )
            .await;

        assert_matches!(
            result,
            Err(Error::CapabilityNotSupported {
                capability: Capability::SignatureHelp,
                ..
            })
        );
    }

    /// `handle_incoming_calls` resolves its server via `client_for_file`
    /// directly (not `prepare_document`), a separate code path from the other
    /// gated handlers -- exercise it explicitly.
    #[tokio::test]
    async fn test_handle_incoming_calls_blocked_when_capability_not_supported() {
        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, _server) = translator_with_capabilities(
            &dir,
            &server_id,
            lsp_types::ServerCapabilities::default(),
        );

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}").unwrap();
        let uri = Url::from_file_path(&path).unwrap().to_string();

        let item = serde_json::json!({
            "name": "test_function",
            "kind": 12,
            "uri": uri,
            "range": {
                "start": {"line": 1, "character": 1},
                "end": {"line": 1, "character": 10}
            },
            "selectionRange": {
                "start": {"line": 1, "character": 1},
                "end": {"line": 1, "character": 10}
            }
        });

        let result = translator
            .handle_incoming_calls(checked_hierarchy_item(item))
            .await;

        assert_matches!(
            result,
            Err(Error::CapabilityNotSupported {
                capability: Capability::CallHierarchy,
                ..
            })
        );
    }

    #[tokio::test]
    async fn test_handle_outgoing_calls_blocked_when_capability_not_supported() {
        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, _server) = translator_with_capabilities(
            &dir,
            &server_id,
            lsp_types::ServerCapabilities::default(),
        );

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}").unwrap();
        let uri = Url::from_file_path(&path).unwrap().to_string();

        let item = serde_json::json!({
            "name": "test_function",
            "kind": 12,
            "uri": uri,
            "range": {
                "start": {"line": 1, "character": 1},
                "end": {"line": 1, "character": 10}
            },
            "selectionRange": {
                "start": {"line": 1, "character": 1},
                "end": {"line": 1, "character": 10}
            }
        });

        let result = translator
            .handle_outgoing_calls(checked_hierarchy_item(item))
            .await;

        assert_matches!(
            result,
            Err(Error::CapabilityNotSupported {
                capability: Capability::CallHierarchy,
                ..
            })
        );
    }

    #[test]
    fn test_cross_file_capabilities_are_the_project_wide_ones() {
        let cross_file: Vec<_> = Capability::ALL
            .into_iter()
            .filter(|capability| capability.is_cross_file())
            .collect();

        assert_eq!(
            cross_file,
            [
                Capability::References,
                Capability::CallHierarchy,
                Capability::Rename,
                Capability::TypeHierarchy,
                Capability::WillRenameFiles,
            ]
        );
    }

    #[tokio::test]
    async fn test_handle_format_document_blocked_when_capability_not_supported() {
        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, _server) = translator_with_capabilities(
            &dir,
            &server_id,
            lsp_types::ServerCapabilities::default(),
        );

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}").unwrap();

        let result = translator
            .handle_format_document(
                client_path(path.to_string_lossy().into_owned()),
                crate::bridge::IndentationRequest::default(),
            )
            .await;

        assert_matches!(
            result,
            Err(Error::CapabilityNotSupported {
                capability: Capability::FormatDocument,
                ..
            })
        );
    }

    #[tokio::test]
    async fn test_handle_call_hierarchy_prepare_blocked_when_capability_not_supported() {
        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, _server) = translator_with_capabilities(
            &dir,
            &server_id,
            lsp_types::ServerCapabilities::default(),
        );

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}").unwrap();

        let result = translator
            .handle_call_hierarchy_prepare(
                client_path(path.to_string_lossy().into_owned()),
                Position::at(1, 1),
            )
            .await;

        assert_matches!(
            result,
            Err(Error::CapabilityNotSupported {
                capability: Capability::CallHierarchy,
                ..
            })
        );
    }

    #[tokio::test]
    async fn test_handle_inlay_hints_blocked_when_capability_not_supported() {
        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, _server) = translator_with_capabilities(
            &dir,
            &server_id,
            lsp_types::ServerCapabilities::default(),
        );

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}").unwrap();

        let result = translator
            .handle_inlay_hints(
                client_path(path.to_string_lossy().into_owned()),
                span(Position::at(1, 1), Position::at(10, 1)),
            )
            .await;

        assert_matches!(
            result,
            Err(Error::CapabilityNotSupported {
                capability: Capability::InlayHints,
                ..
            })
        );
    }

    #[tokio::test]
    async fn test_handle_hover_blocked_when_capability_not_supported() {
        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, _server) = translator_with_capabilities(
            &dir,
            &server_id,
            lsp_types::ServerCapabilities::default(),
        );

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}").unwrap();

        let result = translator
            .handle_hover(
                client_path(path.to_string_lossy().into_owned()),
                Position::at(1, 1),
            )
            .await;

        assert_matches!(
            result,
            Err(Error::CapabilityNotSupported {
                capability: Capability::Hover,
                ..
            })
        );
    }

    #[tokio::test]
    async fn test_handle_definition_blocked_when_capability_not_supported() {
        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, _server) = translator_with_capabilities(
            &dir,
            &server_id,
            lsp_types::ServerCapabilities::default(),
        );

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}").unwrap();

        let result = translator
            .handle_definition(
                client_path(path.to_string_lossy().into_owned()),
                Position::at(1, 1),
                LocationContext::None,
            )
            .await;

        assert_matches!(
            result,
            Err(Error::CapabilityNotSupported {
                capability: Capability::Definition,
                ..
            })
        );
    }

    #[tokio::test]
    async fn test_handle_references_blocked_when_capability_not_supported() {
        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, _server) = translator_with_capabilities(
            &dir,
            &server_id,
            lsp_types::ServerCapabilities::default(),
        );

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}").unwrap();

        let result = translator
            .handle_references(
                client_path(path.to_string_lossy().into_owned()),
                Position::at(1, 1),
                false,
                LocationContext::None,
            )
            .await;

        assert_matches!(
            result,
            Err(Error::CapabilityNotSupported {
                capability: Capability::References,
                ..
            })
        );
    }

    #[tokio::test]
    async fn test_handle_completions_blocked_when_capability_not_supported() {
        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, _server) = translator_with_capabilities(
            &dir,
            &server_id,
            lsp_types::ServerCapabilities::default(),
        );

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}").unwrap();

        let result = translator
            .handle_completions(
                client_path(path.to_string_lossy().into_owned()),
                Position::at(1, 1),
                None,
            )
            .await;

        assert_matches!(
            result,
            Err(Error::CapabilityNotSupported {
                capability: Capability::Completions,
                ..
            })
        );
    }

    #[tokio::test]
    async fn test_handle_document_symbols_blocked_when_capability_not_supported() {
        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, _server) = translator_with_capabilities(
            &dir,
            &server_id,
            lsp_types::ServerCapabilities::default(),
        );

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}").unwrap();

        let result = translator
            .handle_document_symbols(client_path(path.to_string_lossy().into_owned()))
            .await;

        assert_matches!(
            result,
            Err(Error::CapabilityNotSupported {
                capability: Capability::DocumentSymbols,
                ..
            })
        );
    }

    #[tokio::test]
    async fn test_handle_workspace_symbol_blocked_when_capability_not_supported() {
        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, _server) = translator_with_capabilities(
            &dir,
            &server_id,
            lsp_types::ServerCapabilities::default(),
        );

        let result = translator
            .handle_workspace_symbol(WorkspaceQuery::new("main").unwrap(), None, 100)
            .await;

        assert_matches!(
            result,
            Err(Error::CapabilityNotSupported {
                capability: Capability::WorkspaceSymbols,
                ..
            })
        );
    }

    #[tokio::test]
    async fn test_handle_implementation_blocked_when_capability_not_supported() {
        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, _server) = translator_with_capabilities(
            &dir,
            &server_id,
            lsp_types::ServerCapabilities::default(),
        );

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}").unwrap();

        let result = translator
            .handle_implementation(
                client_path(path.to_string_lossy().into_owned()),
                Position::at(1, 1),
                LocationContext::None,
            )
            .await;

        assert_matches!(
            result,
            Err(Error::CapabilityNotSupported {
                capability: Capability::Implementation,
                ..
            })
        );
    }

    #[tokio::test]
    async fn test_handle_type_definition_blocked_when_capability_not_supported() {
        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, _server) = translator_with_capabilities(
            &dir,
            &server_id,
            lsp_types::ServerCapabilities::default(),
        );

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}").unwrap();

        let result = translator
            .handle_type_definition(
                client_path(path.to_string_lossy().into_owned()),
                Position::at(1, 1),
                LocationContext::None,
            )
            .await;

        assert_matches!(
            result,
            Err(Error::CapabilityNotSupported {
                capability: Capability::TypeDefinition,
                ..
            })
        );
    }

    #[tokio::test]
    async fn test_handle_declaration_blocked_when_capability_not_supported() {
        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let (translator, _server) = translator_with_capabilities(
            &dir,
            &server_id,
            lsp_types::ServerCapabilities::default(),
        );

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}").unwrap();

        let result = translator
            .handle_declaration(
                client_path(&path),
                Position::at(1, 1),
                crate::bridge::LocationContext::None,
            )
            .await;

        assert_matches!(
            result,
            Err(Error::CapabilityNotSupported {
                capability: Capability::Declaration,
                ..
            })
        );
    }

    /// Explicit `Some(RenameProvider::Bool(false))` -- as distinct from an absent
    /// (`None`) field -- must also be rejected: some servers advertise a
    /// provider field with an explicit `false` rather than omitting it.
    #[tokio::test]
    async fn test_require_capability_err_when_capability_explicitly_false() {
        let translator = Translator::builder().build();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities {
            rename_provider: Some(lsp_types::RenameProvider::Bool(false)),
            ..Default::default()
        };
        translator.register_server(server_id.clone(), LspServer::new_for_test(caps));

        let result = translator.require_capability(&server_id, Capability::Rename);
        assert_matches!(
            result,
            Err(Error::CapabilityNotSupported {
                capability: Capability::Rename,
                ..
            })
        );
    }

    /// Positive path: when the routed server *does* advertise the gated
    /// capability, the gate must let the request proceed into dispatch rather
    /// than short-circuiting with `CapabilityNotSupported`. Drives the fake
    /// wire to answer the request so the call completes quickly instead of
    /// idling out its internal 30s request timeout.
    #[tokio::test]
    async fn test_handle_rename_proceeds_when_capability_supported() {
        let dir = TempDir::new().unwrap();
        let server_id = ServerId::from_static("rust");
        let caps = lsp_types::ServerCapabilities {
            rename_provider: Some(lsp_types::RenameProvider::Bool(true)),
            ..Default::default()
        };
        let (translator, mut server) = translator_with_capabilities(&dir, &server_id, caps);

        let path = dir.path().join("main.rs");
        fs::write(&path, "fn main() {}").unwrap();
        let path_str = path.to_string_lossy().to_string();

        let handle = {
            let translator = Arc::clone(&translator);
            tokio::spawn(async move {
                translator
                    .handle_rename(
                        client_path(path_str),
                        Position::at(1, 1),
                        crate::bridge::NewName::new("renamed").unwrap(),
                    )
                    .await
            })
        };

        let mut wire = BufReader::new(&mut server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let rename_request = read_framed_message(&mut wire).await;
        assert_eq!(rename_request["method"], "textDocument/rename");
        write_response(
            &mut server.read_half_stdin,
            &rename_request["id"],
            JsonValue::Null,
        )
        .await;

        let result = timeout(Duration::from_secs(2), handle)
            .await
            .expect("handler call should not hang")
            .unwrap();

        assert!(
            !matches!(result, Err(Error::CapabilityNotSupported { .. })),
            "capability is supported, gate must not block dispatch, got {result:?}"
        );
        assert!(
            result.is_ok(),
            "fake server answered, expected Ok: {result:?}"
        );
    }

    /// `forms` are the provider forms that advertise the capability.
    fn assert_gates_on_provider_forms<P>(
        supported: impl Fn(Option<P>) -> bool,
        forms: impl IntoIterator<Item = P>,
        disabled: P,
    ) {
        for form in forms {
            assert!(supported(Some(form)));
        }
        assert!(!supported(Some(disabled)));
        assert!(!supported(None));
    }

    #[test]
    fn selection_range_capability_gates_on_every_provider_form() {
        use lsp_types::SelectionRangeProvider as Provider;

        assert_gates_on_provider_forms(
            |provider| {
                Capability::SelectionRange.is_supported(&lsp_types::ServerCapabilities {
                    selection_range_provider: provider,
                    ..Default::default()
                })
            },
            [
                Provider::Bool(true),
                Provider::SelectionRangeOptions(lsp_types::SelectionRangeOptions::default()),
                Provider::SelectionRangeRegistrationOptions(
                    lsp_types::SelectionRangeRegistrationOptions::default(),
                ),
            ],
            Provider::Bool(false),
        );
    }

    #[test]
    fn folding_range_capability_gates_on_every_provider_form() {
        use lsp_types::FoldingRangeProvider as Provider;

        assert_gates_on_provider_forms(
            |provider| {
                Capability::FoldingRange.is_supported(&lsp_types::ServerCapabilities {
                    folding_range_provider: provider,
                    ..Default::default()
                })
            },
            [
                Provider::Bool(true),
                Provider::FoldingRangeOptions(lsp_types::FoldingRangeOptions::default()),
                Provider::FoldingRangeRegistrationOptions(
                    lsp_types::FoldingRangeRegistrationOptions::default(),
                ),
            ],
            Provider::Bool(false),
        );
    }

    fn three_catch_all_router() -> ToolRouter {
        ToolRouter::catch_all([
            (ServerId::from_static("a"), LanguageId::from_static("rust")),
            (
                ServerId::from_static("b"),
                LanguageId::from_static("python"),
            ),
            (ServerId::from_static("c"), LanguageId::from_static("go")),
        ])
    }

    fn members_of(members: Option<FanOutMembers>) -> Vec<(String, MemberPresence)> {
        members
            .expect("two or more eligible servers")
            .iter()
            .map(|(id, presence)| (id.as_str().to_owned(), *presence))
            .collect()
    }

    #[test]
    fn fan_out_members_classify_presence_in_config_order() {
        let members = workspace_fan_out_members(
            &three_catch_all_router(),
            ToolKind::WorkspaceSymbols,
            |_| false,
            |id| id.as_str() == "a",
            |id| id.as_str() == "b",
            |_| None,
        );
        assert_eq!(
            members_of(members),
            [
                ("a".to_owned(), MemberPresence::Registered),
                ("b".to_owned(), MemberPresence::Initializing),
                ("c".to_owned(), MemberPresence::Absent),
            ]
        );
    }

    #[test]
    fn fan_out_members_drop_refused_servers() {
        let members = workspace_fan_out_members(
            &three_catch_all_router(),
            ToolKind::WorkspaceSymbols,
            |id| id.as_str() == "b",
            |_| true,
            |_| false,
            |_| None,
        );
        let ids: Vec<String> = members_of(members).into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, ["a", "c"]);
    }

    #[test]
    fn fan_out_members_are_none_below_two_eligible_servers() {
        let refused_all_but_one = workspace_fan_out_members(
            &three_catch_all_router(),
            ToolKind::WorkspaceSymbols,
            |id| id.as_str() != "a",
            |_| true,
            |_| false,
            |_| None,
        );
        assert_eq!(refused_all_but_one, None);
        assert_eq!(
            workspace_fan_out_members(
                &ToolRouter::default(),
                ToolKind::WorkspaceSymbols,
                |_| false,
                |_| true,
                |_| false,
                |_| None,
            ),
            None
        );
    }

    /// Opens `name` in `dir` for `lang_a` and returns its validated path.
    async fn open_document(translator: &Translator, dir: &TempDir, name: &str) -> WorkspacePath {
        let path = dir.path().join(name);
        fs::write(&path, "content").unwrap();
        let path = translator
            .validate_path(&client_path(path.to_string_lossy().into_owned()))
            .await
            .unwrap();
        drop(
            translator
                .prepare_document_for_path(&path, ToolKind::Hover)
                .await
                .unwrap(),
        );
        path
    }

    fn diagnostics_cache_for(path: &Path) -> (Arc<Mutex<NotificationCache>>, lsp_types::Uri) {
        let uri = crate::bridge::state::path_to_uri(path).unwrap();
        let mut cache = NotificationCache::new();
        cache.store_diagnostics(&ServerId::from_static("lang_a"), &uri, None, Vec::new());
        (Arc::new(Mutex::new(cache)), uri)
    }

    async fn wire_methods(server: &mut crate::test_lsp::FakeServer, count: usize) -> Vec<String> {
        let mut wire = BufReader::new(&mut server.write_stdout);
        let mut methods = Vec::new();
        for _ in 0..count {
            let message = timeout(Duration::from_secs(5), read_framed_message(&mut wire))
                .await
                .unwrap();
            methods.push(message["method"].as_str().unwrap().to_owned());
        }
        methods
    }

    #[tokio::test]
    async fn test_prune_closes_a_deleted_document_and_drops_its_diagnostics() {
        let dir = TempDir::new().unwrap();
        let (translator, mut server) = single_server_translator(&dir, DocumentLimit::new(10));
        let kept = open_document(&translator, &dir, "kept.aa").await;
        let gone = open_document(&translator, &dir, "gone.aa").await;
        let (cache, uri) = diagnostics_cache_for(gone.as_path());
        let translator =
            translator.reconfigured(|builder| builder.with_notification_cache(Arc::clone(&cache)));
        fs::remove_file(gone.as_path()).unwrap();

        let dropped = translator.prune_vanished_documents().await;
        let again = translator.prune_vanished_documents().await;

        assert_eq!(dropped, [gone.as_path().to_path_buf()]);
        assert_eq!(translator.take_vanished(), dropped);
        assert!(again.is_empty(), "{again:?}");
        assert_eq!(
            translator.open_document_paths(),
            [kept.as_path().to_path_buf()]
        );
        assert!(cache.lock().await.diagnostics(&uri).is_none());
        assert_eq!(
            wire_methods(&mut server, 3).await,
            [
                "textDocument/didOpen",
                "textDocument/didOpen",
                "textDocument/didClose"
            ]
        );
    }

    #[tokio::test]
    async fn test_prune_skips_a_document_in_flight_and_drops_it_later() {
        let dir = TempDir::new().unwrap();
        let (translator, _server) = single_server_translator(&dir, DocumentLimit::new(10));
        let path = open_document(&translator, &dir, "busy.aa").await;
        let guard = translator.document_tracker.mark_in_flight(path.as_path());
        fs::remove_file(path.as_path()).unwrap();

        let busy = translator.prune_vanished_documents().await;
        assert!(busy.is_empty(), "{busy:?}");
        drop(guard);

        assert_eq!(translator.prune_vanished_documents().await.len(), 1);
        assert_eq!(translator.open_document_paths(), Vec::<PathBuf>::new());
    }

    #[tokio::test]
    async fn test_prune_keeps_a_document_whose_stat_fails_for_another_reason() {
        let dir = TempDir::new().unwrap();
        let (translator, _server) = single_server_translator(&dir, DocumentLimit::new(10));
        fs::create_dir(dir.path().join("sub")).unwrap();
        let path = open_document(&translator, &dir, "sub/inner.aa").await;
        fs::remove_file(path.as_path()).unwrap();
        fs::remove_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub"), "now a file").unwrap();
        let expected = std::fs::metadata(path.as_path()).unwrap_err().kind();

        let dropped = translator.prune_vanished_documents().await;

        // Windows reports a path under a file as not found.
        assert_eq!(dropped.is_empty(), expected != std::io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn test_open_of_a_vanished_tracked_document_closes_it() {
        let dir = TempDir::new().unwrap();
        let (translator, mut server) = single_server_translator(&dir, DocumentLimit::new(10));
        let path = open_document(&translator, &dir, "gone.aa").await;
        fs::remove_file(path.as_path()).unwrap();

        let result = translator
            .prepare_document_for_path(&path, ToolKind::Hover)
            .await;

        assert_matches!(result, Err(Error::FileIo { .. }));
        assert_eq!(translator.open_document_paths(), Vec::<PathBuf>::new());
        assert_eq!(
            wire_methods(&mut server, 2).await,
            ["textDocument/didOpen", "textDocument/didClose"]
        );
    }

    /// Answers every `textDocument/references` with one location in each file
    /// the server holds open and every diagnostic pull with nothing, recording
    /// the wire traffic as `(method, uri)`.
    fn spawn_references_server(
        mut server: crate::test_lsp::FakeServer,
    ) -> Arc<StdMutex<Vec<(String, String)>>> {
        let log = Arc::new(StdMutex::new(Vec::new()));
        let recorded = Arc::clone(&log);
        tokio::spawn(async move {
            let mut wire = BufReader::new(&mut server.write_stdout);
            let mut open = std::collections::BTreeSet::new();
            loop {
                let message = crate::test_lsp::next_framed_message(&mut wire).await;
                let method = message["method"].as_str().unwrap_or_default().to_owned();
                let uri = message["params"]["textDocument"]["uri"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                match method.as_str() {
                    "textDocument/didOpen" => {
                        open.insert(uri.clone());
                    }
                    "textDocument/didClose" => {
                        open.remove(&uri);
                    }
                    _ => {}
                }
                lock_std(&recorded).push((method.clone(), uri));
                if method == "textDocument/references" {
                    let locations: Vec<JsonValue> = open
                        .iter()
                        .map(|uri| {
                            serde_json::json!({"uri": uri, "range": {
                                "start": {"line": 0, "character": 0},
                                "end": {"line": 0, "character": 1},
                            }})
                        })
                        .collect();
                    write_response(
                        &mut server.read_half_stdin,
                        &message["id"],
                        JsonValue::Array(locations),
                    )
                    .await;
                }
                if method == "textDocument/diagnostic" {
                    write_response(
                        &mut server.read_half_stdin,
                        &message["id"],
                        serde_json::json!({"kind": "full", "items": []}),
                    )
                    .await;
                }
            }
        });
        log
    }

    /// #1000: no sweep runs here, so only the pre-call check can close a file.
    #[tokio::test]
    async fn test_deleted_documents_are_closed_before_the_references_request() {
        let dir = TempDir::new().unwrap();
        let (translator, server) = single_server_translator(&dir, DocumentLimit::new(400));
        let log = spawn_references_server(server);
        let anchor = open_document(&translator, &dir, "anchor.aa").await;
        let mut paths = Vec::new();
        for index in 0..300 {
            paths.push(open_document(&translator, &dir, &format!("f{index:04}.aa")).await);
        }

        for step in 1..=10 {
            let doomed = paths[(step * 89) % paths.len()].as_path();
            let uri = crate::bridge::state::path_to_uri(doomed).unwrap();
            fs::remove_file(doomed).unwrap();

            let result = translator
                .handle_references(
                    client_path(anchor.as_path().to_string_lossy().into_owned()),
                    pos(1, 1),
                    true,
                    LocationContext::None,
                )
                .await
                .unwrap();

            let log = lock_std(&log);
            let closed = log
                .iter()
                .position(|(method, closed)| {
                    method == "textDocument/didClose" && closed.as_str() == uri.as_ref()
                })
                .expect("the deleted file was closed");
            let requested = log
                .iter()
                .rposition(|(method, _)| method == "textDocument/references")
                .expect("the request was sent");
            drop(log);
            assert!(closed < requested, "closed after the request: {uri:?}");
            let answer = serde_json::to_string(&result).unwrap();
            assert!(!answer.contains(uri.as_ref() as &str), "{uri:?}");
        }
    }

    /// Runs references on `anchor` and returns the wire traffic that preceded
    /// the request.
    async fn traffic_before_references(
        translator: &Translator,
        anchor: &WorkspacePath,
        log: &StdMutex<Vec<(String, String)>>,
    ) -> Vec<(String, String)> {
        lock_std(log).clear();
        traffic_up_to_references(translator, anchor, log).await
    }

    /// The traffic logged so far up to the preparation of a references request.
    async fn traffic_up_to_references(
        translator: &Translator,
        anchor: &WorkspacePath,
        log: &StdMutex<Vec<(String, String)>>,
    ) -> Vec<(String, String)> {
        translator
            .handle_references(
                client_path(anchor.as_path().to_string_lossy().into_owned()),
                pos(1, 1),
                true,
                LocationContext::None,
            )
            .await
            .unwrap();
        let log = lock_std(log);
        let requested = log
            .iter()
            .rposition(|(method, _)| method == "textDocument/references")
            .expect("the request was sent");
        log[..requested].to_vec()
    }

    /// #1161: the server answers from its own copy, so an edit of a file no
    /// call names must reach it before the request.
    #[tokio::test]
    async fn test_edited_documents_are_resynced_before_the_references_request() {
        let dir = TempDir::new().unwrap();
        let (translator, server) = single_server_translator(&dir, DocumentLimit::new(10));
        let log = spawn_references_server(server);
        let anchor = open_document(&translator, &dir, "anchor.aa").await;
        let edited = open_document(&translator, &dir, "edited.aa").await;
        let untouched = open_document(&translator, &dir, "untouched.aa").await;
        let uri = |path: &WorkspacePath| {
            let uri = crate::bridge::state::path_to_uri(path.as_path()).unwrap();
            uri.as_ref().to_owned()
        };
        fs::write(edited.as_path(), "inserted\ncontent").unwrap();

        let sent = traffic_before_references(&translator, &anchor, &log).await;

        let changed = ("textDocument/didChange".to_owned(), uri(&edited));
        assert!(sent.contains(&changed), "{sent:?}");
        let spurious = ("textDocument/didChange".to_owned(), uri(&untouched));
        assert!(!sent.contains(&spurious), "{sent:?}");
        assert_eq!(
            translator.document_tracker.text(edited.as_path()).unwrap(),
            "inserted\ncontent"
        );
    }

    /// What these answer with can be declared in any open document, so those
    /// are resynced for them too.
    #[tokio::test]
    async fn test_positioned_requests_resync_edited_documents() {
        let dir = TempDir::new().unwrap();
        let (translator, server) = single_server_translator(&dir, DocumentLimit::new(10));
        let log = spawn_references_server(server);
        let anchor = open_document(&translator, &dir, "anchor.aa").await;
        let edited = open_document(&translator, &dir, "edited.aa").await;
        let uri = crate::bridge::state::path_to_uri(edited.as_path()).unwrap();
        let changed = ("textDocument/didChange".to_owned(), uri.as_ref().to_owned());

        for (round, capability) in [
            Capability::Definition,
            Capability::Declaration,
            Capability::Implementation,
            Capability::TypeDefinition,
            Capability::Hover,
            Capability::Completions,
            Capability::SignatureHelp,
            Capability::CodeActions,
            Capability::InlayHints,
        ]
        .into_iter()
        .enumerate()
        {
            fs::write(edited.as_path(), "x".repeat(round + 20)).unwrap();
            lock_std(&log).clear();

            let _document = translator
                .prepare_gated_document(
                    &client_path(anchor.as_path().to_string_lossy().into_owned()),
                    IndexingGate::Required(capability),
                )
                .await
                .unwrap();

            tokio::time::timeout(Duration::from_secs(5), async {
                while !lock_std(&log).contains(&changed) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{capability:?} did not resync the edited file"));
        }
    }

    async fn prepare_for(
        translator: &Translator,
        anchor: &WorkspacePath,
        capability: Capability,
    ) -> Result<()> {
        let anchor = client_path(anchor.as_path().to_string_lossy().into_owned());
        translator
            .prepare_gated_document(&anchor, IndexingGate::Required(capability))
            .await
            .map(drop)
    }

    fn wire_entry(method: &str, path: &WorkspacePath) -> (String, String) {
        let uri = crate::bridge::state::path_to_uri(path.as_path()).unwrap();
        (method.to_owned(), uri.as_ref().to_owned())
    }

    /// A link out of the roots cannot be sent, and closing the document would
    /// make the server read the target itself, so no edit is computed.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_edits_are_refused_while_a_server_holds_old_content() {
        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let (translator, server) = single_server_translator(&dir, DocumentLimit::new(10));
        let log = spawn_references_server(server);
        let anchor = open_document(&translator, &dir, "anchor.aa").await;
        let linked = open_document(&translator, &dir, "linked.aa").await;
        let target = outside.path().join("secret.aa");
        fs::write(&target, "outside").unwrap();
        fs::remove_file(linked.as_path()).unwrap();
        std::os::unix::fs::symlink(&target, linked.as_path()).unwrap();

        lock_std(&log).clear();
        for capability in [
            Capability::Rename,
            Capability::CodeActions,
            Capability::WillRenameFiles,
        ] {
            assert_matches!(
                prepare_for(&translator, &anchor, capability).await,
                Err(Error::DocumentsOutOfSync { path, .. }) if path == linked.as_path(),
                "{capability:?}"
            );
        }
        prepare_for(&translator, &anchor, Capability::Hover)
            .await
            .unwrap();
        let sent = traffic_up_to_references(&translator, &anchor, &log).await;

        assert!(!sent.contains(&wire_entry("textDocument/didClose", &linked)));
        assert_eq!(
            translator.document_tracker.open_state(linked.as_path()),
            crate::bridge::DocumentOpenState::Open
        );
    }

    /// A path that names no file any more is forgotten like a deleted one, so
    /// it does not block edits for good.
    #[tokio::test]
    async fn test_a_path_that_stops_naming_a_file_does_not_block_edits() {
        let dir = TempDir::new().unwrap();
        let (translator, server) = single_server_translator(&dir, DocumentLimit::new(10));
        let log = spawn_references_server(server);
        let anchor = open_document(&translator, &dir, "anchor.aa").await;
        fs::create_dir(dir.path().join("sub")).unwrap();
        let orphaned = open_document(&translator, &dir, "sub/orphaned.aa").await;
        let replaced = open_document(&translator, &dir, "replaced.aa").await;
        fs::remove_file(replaced.as_path()).unwrap();
        fs::create_dir(replaced.as_path()).unwrap();
        fs::remove_dir_all(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub"), "now a file").unwrap();
        lock_std(&log).clear();

        prepare_for(&translator, &anchor, Capability::Rename)
            .await
            .unwrap();
        let sent = traffic_up_to_references(&translator, &anchor, &log).await;

        for gone in [&orphaned, &replaced] {
            assert_eq!(
                translator.document_tracker.open_state(gone.as_path()),
                crate::bridge::DocumentOpenState::NotOpen,
                "{sent:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_a_file_replaced_by_a_link_inside_the_roots_is_closed() {
        let dir = TempDir::new().unwrap();
        let (translator, server) = single_server_translator(&dir, DocumentLimit::new(10));
        let log = spawn_references_server(server);
        let anchor = open_document(&translator, &dir, "anchor.aa").await;
        let linked = open_document(&translator, &dir, "linked.aa").await;
        let target = canonical_dir(&dir).join("target.aa");
        fs::write(&target, "moved\ncontent").unwrap();
        fs::remove_file(linked.as_path()).unwrap();
        std::os::unix::fs::symlink(&target, linked.as_path()).unwrap();
        lock_std(&log).clear();

        prepare_for(&translator, &anchor, Capability::Rename)
            .await
            .unwrap();
        let sent = traffic_up_to_references(&translator, &anchor, &log).await;

        assert_eq!(
            translator.document_tracker.open_state(linked.as_path()),
            crate::bridge::DocumentOpenState::NotOpen,
            "{sent:?}"
        );
    }

    /// A file that still exists keeps its diagnostics and is not announced as
    /// vanished, whatever stops its content from being sent.
    #[tokio::test]
    async fn test_a_document_that_cannot_be_sent_keeps_its_diagnostics() {
        let dir = TempDir::new().unwrap();
        let (translator, server) = single_server_translator(&dir, DocumentLimit::new(10));
        let _log = spawn_references_server(server);
        let broken = open_document(&translator, &dir, "broken.aa").await;
        let (cache, uri) = diagnostics_cache_for(broken.as_path());
        let translator =
            translator.reconfigured(|builder| builder.with_notification_cache(Arc::clone(&cache)));
        fs::write(broken.as_path(), [0xff, 0xfe, 0xfd]).unwrap();

        translator.refresh_all_open_documents().await;

        assert_eq!(
            translator.document_tracker.open_state(broken.as_path()),
            crate::bridge::DocumentOpenState::NotOpen
        );
        assert!(
            cache
                .lock()
                .await
                .diagnostic_sources(&uri)
                .merge()
                .is_some()
        );
        assert_eq!(translator.take_vanished(), [] as [PathBuf; 0]);
    }

    /// A server whose connection is gone is left alone: the document and its
    /// diagnostics belong to the other servers too.
    #[tokio::test]
    async fn test_a_dead_server_does_not_cost_a_live_one_its_diagnostics() {
        let dir = TempDir::new().unwrap();
        let (translator, server) = single_server_translator(&dir, DocumentLimit::new(10));
        let log = spawn_references_server(server);
        let shared = open_document(&translator, &dir, "shared.aa").await;
        let (cache, uri) = diagnostics_cache_for(shared.as_path());
        let translator =
            translator.reconfigured(|builder| builder.with_notification_cache(Arc::clone(&cache)));
        let other = ServerId::from_static("other");
        let (client, dead) = fake_lsp_client();
        translator.register_client(other.clone(), client.clone());
        drop(
            translator
                .open_prepared(other.clone(), client.clone(), &shared, Access::Use, None)
                .await
                .unwrap(),
        );
        drop(dead);
        timeout(Duration::from_secs(5), async {
            while !client.is_message_loop_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        fs::write(shared.as_path(), "inserted\ncontent").unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let refreshed = translator
            .refresh_open_documents(&other, &client, Saves::Withhold, deadline)
            .await;
        translator.refresh_all_open_documents().await;

        assert_eq!(refreshed, Refreshed::Behind(shared.as_path().to_path_buf()));
        assert!(
            cache
                .lock()
                .await
                .diagnostic_sources(&uri)
                .merge()
                .is_some()
        );
        assert_eq!(
            translator.document_tracker.open_state(shared.as_path()),
            crate::bridge::DocumentOpenState::Open
        );
        timeout(Duration::from_secs(5), async {
            while !lock_std(&log).contains(&wire_entry("textDocument/didChange", &shared)) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    fn advertise_save(translator: &Translator) {
        translator.register_server(
            ServerId::from_static("lang_a"),
            LspServer::new_for_test(lsp_types::ServerCapabilities {
                text_document_sync: Some(lsp_types::TextDocumentSync::Options(
                    lsp_types::TextDocumentSyncOptions {
                        save: Some(lsp_types::Save::Bool(true)),
                        ..Default::default()
                    },
                )),
                references_provider: Some(lsp_types::ReferencesProvider::Bool(true)),
                ..Default::default()
            }),
        );
    }

    /// A save given up on while it waits for room is still owed.
    #[tokio::test]
    async fn test_a_dropped_did_save_is_still_owed() {
        let dir = TempDir::new().unwrap();
        let (translator, server) = single_server_translator(&dir, DocumentLimit::new(10));
        advertise_save(&translator);
        let log = spawn_references_server(server);
        let path = open_document(&translator, &dir, "edited.aa").await;
        fs::write(path.as_path(), "inserted\ncontent").unwrap();
        let doc = translator
            .prepare_document_for_path(&path, ToolKind::Hover)
            .await
            .unwrap();
        let changed = wire_entry("textDocument/didChange", &path);
        timeout(Duration::from_secs(5), async {
            while !lock_std(&log).contains(&changed) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let queue = doc.client().occupy_queue_for_test();

        let sent = timeout(Duration::from_millis(50), translator.send_did_save(&doc)).await;

        assert_matches!(sent, Err(_));
        assert!(
            translator
                .document_tracker
                .is_unsaved(doc.path(), doc.server_id())
        );
        drop(queue);
    }

    /// A request-time resync sends no `didSave`; the workspace read sends the
    /// one still owed, and none for a file whose time alone changed.
    #[tokio::test]
    async fn test_saves_are_announced_only_for_the_workspace_read() {
        let dir = TempDir::new().unwrap();
        let (translator, server) = single_server_translator(&dir, DocumentLimit::new(10));
        advertise_save(&translator);
        let log = spawn_references_server(server);
        let anchor = open_document(&translator, &dir, "anchor.aa").await;
        let edited = open_document(&translator, &dir, "edited.aa").await;
        let touched = open_document(&translator, &dir, "touched.aa").await;
        fs::write(edited.as_path(), "inserted\ncontent").unwrap();
        fs::File::options()
            .write(true)
            .open(touched.as_path())
            .unwrap()
            .set_modified(std::time::SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        let saved = wire_entry("textDocument/didSave", &edited);

        let before_request = traffic_before_references(&translator, &anchor, &log).await;
        lock_std(&log).clear();
        translator.refresh_all_open_documents().await;
        translator.refresh_all_open_documents().await;
        let after = traffic_up_to_references(&translator, &anchor, &log).await;

        let save_traffic = |sent: &[(String, String)]| {
            sent.iter()
                .filter(|(method, _)| method == "textDocument/didSave")
                .cloned()
                .collect::<Vec<_>>()
        };
        assert!(before_request.contains(&wire_entry("textDocument/didChange", &edited)));
        assert_eq!(save_traffic(&before_request), []);
        assert_eq!(save_traffic(&after), [saved]);
    }

    /// A resync that cannot be sent in time leaves the server behind, so no
    /// edit is computed and the workspace read gives up on its own budget.
    #[tokio::test]
    async fn test_a_resync_that_misses_its_deadline_refuses_edits() {
        let dir = TempDir::new().unwrap();
        let (translator, server) = single_server_translator(&dir, DocumentLimit::new(10));
        let log = spawn_references_server(server);
        let anchor = open_document(&translator, &dir, "anchor.aa").await;
        let edited = open_document(&translator, &dir, "edited.aa").await;
        let opened = wire_entry("textDocument/didOpen", &edited);
        timeout(Duration::from_secs(5), async {
            while !lock_std(&log).contains(&opened) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        fs::write(edited.as_path(), "inserted\ncontent").unwrap();
        let client = lock_std(&translator.servers)
            .client(&ServerId::from_static("lang_a"))
            .unwrap();
        let queue = client.occupy_queue_for_test();
        tokio::time::pause();

        let started = tokio::time::Instant::now();
        translator.refresh_all_open_documents().await;
        let waited = started.elapsed();
        let rename = prepare_for(&translator, &anchor, Capability::Rename).await;

        assert!(
            (Duration::from_secs(2)..Duration::from_secs(3)).contains(&waited),
            "{waited:?}"
        );
        assert_matches!(
            rename,
            Err(Error::DocumentsOutOfSync { path, .. }) if path == edited.as_path()
        );
        drop(queue);
    }

    /// A server checks a file against the others it has open.
    #[tokio::test]
    async fn test_edited_documents_are_resynced_before_a_diagnostics_pull() {
        let dir = TempDir::new().unwrap();
        let (translator, server) = single_server_translator(&dir, DocumentLimit::new(10));
        let log = spawn_references_server(server);
        let anchor = open_document(&translator, &dir, "anchor.aa").await;
        let edited = open_document(&translator, &dir, "edited.aa").await;
        fs::write(edited.as_path(), "inserted\ncontent").unwrap();
        lock_std(&log).clear();

        translator
            .handle_diagnostics(
                client_path(anchor.as_path().to_string_lossy().into_owned()),
                ResultContext::None,
                &Mutex::new(NotificationCache::new()),
            )
            .await
            .unwrap();

        let sent = lock_std(&log).clone();
        let position = |entry: &(String, String)| sent.iter().position(|one| one == entry);
        let changed = position(&wire_entry("textDocument/didChange", &edited));
        let pulled = position(&wire_entry("textDocument/diagnostic", &anchor));
        assert!(changed.is_some() && changed < pulled, "{sent:?}");
    }

    /// `touch` must not leave a file marked stale for good, and an edit must
    /// mark it until the server reports again.
    #[tokio::test]
    async fn test_an_open_document_is_stale_only_once_its_content_changed() {
        let dir = TempDir::new().unwrap();
        let (translator, server) = single_server_translator(&dir, DocumentLimit::new(10));
        let _log = spawn_references_server(server);
        let file = open_document(&translator, &dir, "file.aa").await;
        let uri = crate::bridge::state::path_to_uri(file.as_path()).unwrap();
        let mut cache = NotificationCache::new();
        cache.store_diagnostics(
            &ServerId::from_static("lang_a"),
            &uri,
            None,
            vec![lsp_diag(
                0,
                1,
                lsp_types::DiagnosticSeverity::Error,
                "broken",
                None,
            )],
        );
        let cache = Mutex::new(cache);
        let roots = WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap();
        let stale = async || {
            translator.refresh_all_open_documents().await;
            let result = translator
                .handle_workspace_diagnostics(&cache, &roots, ReportedSeverity::Hint, 10)
                .await;
            result.files[0].stale
        };

        fs::File::options()
            .write(true)
            .open(file.as_path())
            .unwrap()
            .set_modified(std::time::SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        assert!(!stale().await, "only the time changed");

        fs::write(file.as_path(), "other\ncontent").unwrap();
        fs::File::options()
            .write(true)
            .open(file.as_path())
            .unwrap()
            .set_modified(std::time::SystemTime::now() + Duration::from_secs(120))
            .unwrap();
        assert!(stale().await, "the content changed");
    }

    /// A changed file that cannot be sent is closed, so the server reads it
    /// from disk instead of answering from the old content.
    #[tokio::test]
    async fn test_a_document_that_cannot_be_resynced_is_closed_before_the_request() {
        let dir = TempDir::new().unwrap();
        let (translator, server) = single_server_translator(&dir, DocumentLimit::new(10));
        let log = spawn_references_server(server);
        let anchor = open_document(&translator, &dir, "anchor.aa").await;
        let broken = open_document(&translator, &dir, "broken.aa").await;
        let uri = crate::bridge::state::path_to_uri(broken.as_path()).unwrap();
        fs::write(broken.as_path(), [0xff, 0xfe, 0xfd]).unwrap();

        let sent = traffic_before_references(&translator, &anchor, &log).await;

        let closed = ("textDocument/didClose".to_owned(), uri.as_ref().to_owned());
        assert!(sent.contains(&closed), "{sent:?}");
        assert_eq!(
            translator.document_tracker.open_state(broken.as_path()),
            crate::bridge::DocumentOpenState::NotOpen
        );
    }

    #[tokio::test]
    async fn test_prune_beyond_the_bound_reaches_every_document_in_two_calls() {
        let dir = TempDir::new().unwrap();
        let (translator, _server) = single_server_translator(&dir, DocumentLimit::new(0));
        let root = canonical_dir(&dir);
        let paths: Vec<PathBuf> = (0..1100)
            .map(|index| root.join(format!("f{index:04}.aa")))
            .collect();
        for path in &paths {
            translator
                .document_tracker
                .open(path.clone(), String::new())
                .unwrap();
        }

        let first = translator.next_vanish_candidates();
        let second = translator.next_vanish_candidates();

        assert_eq!(first.len(), MAX_VANISH_STATS_PER_CALL);
        assert_eq!(second.len(), MAX_VANISH_STATS_PER_CALL);
        let examined: HashSet<&PathBuf> = first.iter().chain(&second).collect();
        assert_eq!(examined.len(), paths.len());
    }

    #[test]
    fn test_vanished_queue_is_deduplicated_and_drops_the_oldest() {
        let paths: Vec<PathBuf> = (0..MAX_VANISHED_QUEUE + 10)
            .map(|i| PathBuf::from(format!("/w/{i}")))
            .collect();
        let mut queue = VecDeque::new();

        queue_vanished(&mut queue, &paths);
        queue_vanished(&mut queue, &paths[MAX_VANISHED_QUEUE..]);

        assert_eq!(queue.len(), MAX_VANISHED_QUEUE);
        assert_eq!(queue.front(), Some(&paths[10]));
        assert_eq!(queue.back(), paths.last());
    }
}
