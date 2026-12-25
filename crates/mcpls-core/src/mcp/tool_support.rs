//! Typed catalogue of the MCP tool surface and the `get_tool_support` report.
//!
//! [`McpTool`] names every tool exactly once and declares, via
//! [`McpTool::spec`], its name and which LSP route (if any) serves it, so the
//! report is derived from the same routing vocabulary the bridge enforces with.

use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::hash_map::Entry;

use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::bridge::{
    Capability, MemberStatus, MemberSupport, NotStartedReason, RouteSupport, ToolSupportSnapshot,
};
use crate::config::{LanguageId, McpConfig, ServerId, ToolKind, ToolPrefix};
use crate::redaction::{Redactions, ServerText};
use crate::util::{MAX_ECHOED_NAME_BYTES, escape_bounded};

/// Where a tool's request is served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolBackend {
    /// Routed per file, by the language of the file argument.
    Document(ToolKind),
    /// Routed workspace-wide, without a language.
    Workspace(ToolKind),
    /// Answered by mcpls itself; needs no language server.
    Local,
}

/// The static description of one [`McpTool`]: the single record from which
/// [`McpTool::name`] and [`McpTool::spec`] are derived.
#[derive(Debug, Clone, Copy)]
pub(super) struct ToolSpec {
    /// The unprefixed MCP tool name.
    pub(super) name: &'static str,
    /// The route serving the tool.
    pub(super) backend: ToolBackend,
}

/// Every MCP tool mcpls exposes, one variant per `#[tool]` handler.
///
/// Public so that [`ToolSelection`](crate::config::ToolSelection) can name
/// tools in the configuration. A tool is spelled by its unprefixed name; any
/// other spelling, including a prefixed one, fails to deserialize.
///
/// # Examples
///
/// ```
/// use mcpls_core::config::ServerConfig;
///
/// let known = "[mcp]\ntools = { disabled = [\"restart_server\"] }";
/// assert!(toml::from_str::<ServerConfig>(known).is_ok());
/// let unknown = "[mcp]\ntools = { disabled = [\"no_such_tool\"] }";
/// assert!(toml::from_str::<ServerConfig>(unknown).is_err());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum McpTool {
    /// `get_hover`: type and documentation of a symbol.
    GetHover,
    /// `get_definition`: where a symbol is defined.
    GetDefinition,
    /// `get_references`: where a symbol is used.
    GetReferences,
    /// `get_diagnostics`: pulls a file's diagnostics.
    GetDiagnostics,
    /// `rename_symbol`: proposes the edits of a rename.
    RenameSymbol,
    /// `get_completions`: completion candidates at a position.
    GetCompletions,
    /// `get_document_symbols`: the symbols of a file.
    GetDocumentSymbols,
    /// `format_document`: proposes formatting edits for a file.
    FormatDocument,
    /// `workspace_symbol_search`: finds symbols by name across the workspace.
    WorkspaceSymbolSearch,
    /// `get_code_actions`: quick fixes and refactorings for a range.
    GetCodeActions,
    /// `prepare_call_hierarchy`: the callable items at a position.
    PrepareCallHierarchy,
    /// `get_incoming_calls`: the callers of an item.
    GetIncomingCalls,
    /// `get_outgoing_calls`: the callees of an item.
    GetOutgoingCalls,
    /// `prepare_type_hierarchy`: the type items at a position.
    PrepareTypeHierarchy,
    /// `get_supertypes`: the base types of an item.
    GetSupertypes,
    /// `get_subtypes`: the derived types of an item.
    GetSubtypes,
    /// `prepare_rename`: whether a position can be renamed.
    PrepareRename,
    /// `get_file_rename_edits`: the edits a server wants when a file is renamed.
    GetFileRenameEdits,
    /// `get_document_highlights`: occurrences of a symbol within its file.
    GetDocumentHighlights,
    /// `format_range`: proposes formatting edits for a range.
    FormatRange,
    /// `get_selection_ranges`: nested syntactic ranges around positions.
    GetSelectionRanges,
    /// `get_folding_ranges`: the collapsible regions of a file.
    GetFoldingRanges,
    /// `get_cached_diagnostics`: diagnostics the server already published.
    GetCachedDiagnostics,
    /// `get_workspace_diagnostics`: counts of the published diagnostics of every file.
    GetWorkspaceDiagnostics,
    /// `get_server_logs`: recent language server log messages.
    GetServerLogs,
    /// `get_server_messages`: recent messages language servers showed.
    GetServerMessages,
    /// `get_signature_help`: parameters of the call at a position.
    GetSignatureHelp,
    /// `go_to_implementation`: implementations of a trait or interface member.
    GoToImplementation,
    /// `go_to_type_definition`: where the type of a symbol is defined.
    GoToTypeDefinition,
    /// `get_inlay_hints`: inferred type and parameter annotations in a range.
    GetInlayHints,
    /// `get_tool_support`: which tools work for which languages.
    GetToolSupport,
    /// `go_to_declaration`: where a symbol is declared.
    GoToDeclaration,
    /// `restart_server`: restarts language server processes.
    RestartServer,
}

impl McpTool {
    /// Every tool, in registration order.
    pub(crate) const ALL: [Self; 33] = [
        Self::GetHover,
        Self::GetDefinition,
        Self::GetReferences,
        Self::GetDiagnostics,
        Self::RenameSymbol,
        Self::GetCompletions,
        Self::GetDocumentSymbols,
        Self::FormatDocument,
        Self::WorkspaceSymbolSearch,
        Self::GetCodeActions,
        Self::PrepareCallHierarchy,
        Self::GetIncomingCalls,
        Self::GetOutgoingCalls,
        Self::PrepareTypeHierarchy,
        Self::GetSupertypes,
        Self::GetSubtypes,
        Self::PrepareRename,
        Self::GetFileRenameEdits,
        Self::GetDocumentHighlights,
        Self::FormatRange,
        Self::GetSelectionRanges,
        Self::GetFoldingRanges,
        Self::GetCachedDiagnostics,
        Self::GetWorkspaceDiagnostics,
        Self::GetServerLogs,
        Self::GetServerMessages,
        Self::GetSignatureHelp,
        Self::GoToImplementation,
        Self::GoToTypeDefinition,
        Self::GetInlayHints,
        Self::GetToolSupport,
        Self::GoToDeclaration,
        Self::RestartServer,
    ];

    /// Byte length of the longest unprefixed tool name.
    #[expect(
        clippy::indexing_slicing,
        reason = "the loop condition keeps `i` below `ALL.len()`"
    )]
    pub(super) const MAX_NAME_BYTES: usize = {
        let mut max = 0;
        let mut i = 0;
        while i < Self::ALL.len() {
            let len = Self::ALL[i].name().len();
            if len > max {
                max = len;
            }
            i += 1;
        }
        max
    };

    /// The name and route of this tool.
    pub(super) const fn spec(self) -> ToolSpec {
        use ToolBackend::{Document, Local, Workspace};
        let (name, backend) = match self {
            Self::GetHover => ("get_hover", Document(ToolKind::Hover)),
            Self::GetDefinition => ("get_definition", Document(ToolKind::Definition)),
            Self::GetReferences => ("get_references", Document(ToolKind::References)),
            Self::GetDiagnostics => ("get_diagnostics", Document(ToolKind::Diagnostics)),
            Self::RenameSymbol => ("rename_symbol", Document(ToolKind::Rename)),
            Self::GetCompletions => ("get_completions", Document(ToolKind::Completions)),
            Self::GetDocumentSymbols => {
                ("get_document_symbols", Document(ToolKind::DocumentSymbols))
            }
            Self::FormatDocument => ("format_document", Document(ToolKind::FormatDocument)),
            Self::WorkspaceSymbolSearch => (
                "workspace_symbol_search",
                Workspace(ToolKind::WorkspaceSymbols),
            ),
            Self::GetCodeActions => ("get_code_actions", Document(ToolKind::CodeActions)),
            Self::PrepareCallHierarchy => {
                ("prepare_call_hierarchy", Document(ToolKind::CallHierarchy))
            }
            Self::GetIncomingCalls => ("get_incoming_calls", Document(ToolKind::CallHierarchy)),
            Self::GetOutgoingCalls => ("get_outgoing_calls", Document(ToolKind::CallHierarchy)),
            Self::PrepareTypeHierarchy => {
                ("prepare_type_hierarchy", Document(ToolKind::TypeHierarchy))
            }
            Self::GetSupertypes => ("get_supertypes", Document(ToolKind::TypeHierarchy)),
            Self::GetSubtypes => ("get_subtypes", Document(ToolKind::TypeHierarchy)),
            Self::PrepareRename => ("prepare_rename", Document(ToolKind::Rename)),
            Self::GetFileRenameEdits => ("get_file_rename_edits", Document(ToolKind::Rename)),
            Self::GetDocumentHighlights => (
                "get_document_highlights",
                Document(ToolKind::DocumentHighlights),
            ),
            Self::FormatRange => ("format_range", Document(ToolKind::FormatRange)),
            Self::GetSelectionRanges => {
                ("get_selection_ranges", Document(ToolKind::SelectionRange))
            }
            Self::GetFoldingRanges => ("get_folding_ranges", Document(ToolKind::FoldingRange)),
            Self::GetCachedDiagnostics => ("get_cached_diagnostics", Local),
            Self::GetWorkspaceDiagnostics => ("get_workspace_diagnostics", Local),
            Self::GetServerLogs => ("get_server_logs", Local),
            Self::GetServerMessages => ("get_server_messages", Local),
            Self::GetSignatureHelp => ("get_signature_help", Document(ToolKind::SignatureHelp)),
            Self::GoToImplementation => {
                ("go_to_implementation", Document(ToolKind::Implementation))
            }
            Self::GoToTypeDefinition => {
                ("go_to_type_definition", Document(ToolKind::TypeDefinition))
            }
            Self::GetInlayHints => ("get_inlay_hints", Document(ToolKind::InlayHints)),
            Self::GetToolSupport => ("get_tool_support", Local),
            Self::GoToDeclaration => ("go_to_declaration", Document(ToolKind::Declaration)),
            Self::RestartServer => ("restart_server", Local),
        };
        ToolSpec { name, backend }
    }

    /// The unprefixed MCP tool name.
    pub(crate) const fn name(self) -> &'static str {
        self.spec().name
    }

    /// The tool named `name` (unprefixed).
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tool| tool.name() == name)
    }

    /// The capability this tool's call is gated on, or `None` when it is
    /// ungated or answered locally. A tool sharing another tool's route can
    /// need a different capability (`prepare_rename` on the `Rename` route),
    /// so this is per tool, not per [`ToolKind`].
    pub(super) const fn capability(self) -> Option<Capability> {
        match self {
            Self::PrepareRename => Some(Capability::PrepareRename),
            Self::GetFileRenameEdits => Some(Capability::WillRenameFiles),
            _ => match self.spec().backend {
                ToolBackend::Document(kind) | ToolBackend::Workspace(kind) => {
                    Capability::for_tool(kind)
                }
                ToolBackend::Local => None,
            },
        }
    }
}

impl Serialize for McpTool {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

impl<'de> Deserialize<'de> for McpTool {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        Self::from_name(&name).ok_or_else(|| {
            serde::de::Error::custom(format_args!(
                "unknown tool `{}` (use an unprefixed tool name)",
                escape_bounded(&name, MAX_ECHOED_NAME_BYTES)
            ))
        })
    }
}

/// The client-visible name of `name` under an optional configured prefix.
pub(super) fn prefixed_tool_name(prefix: Option<&ToolPrefix>, name: &str) -> String {
    prefix.map_or_else(|| name.to_string(), |prefix| format!("{prefix}_{name}"))
}

/// How the tools of one server are named and which of them a client can call.
///
/// Crate-internal: [`crate::mcp`] re-exports it as `pub(crate)`.
///
/// Every text that points the client at another tool (descriptions, error
/// hints, the skill, the instructions) spells it through this type, so a
/// prefix or a tool selection never leaves a name the client cannot see.
/// [`Self::default`] is the unprefixed server that exposes every tool.
#[derive(Debug, Clone, Copy, Default)]
pub struct ToolNames<'a> {
    mcp: Option<&'a McpConfig>,
}

impl<'a> ToolNames<'a> {
    /// The naming and selection configured in `mcp`.
    pub(crate) const fn of(mcp: &'a McpConfig) -> Self {
        Self { mcp: Some(mcp) }
    }

    /// Whether `tool` is listed and callable.
    pub(crate) fn exposes(self, tool: McpTool) -> bool {
        self.mcp.is_none_or(|mcp| mcp.exposes(tool))
    }

    /// The name `tools/list` gives `tool`.
    pub(crate) fn name(self, tool: McpTool) -> String {
        prefixed_tool_name(
            self.mcp.and_then(|mcp| mcp.tool_prefix.as_ref()),
            tool.name(),
        )
    }

    /// Fills the placeholders of `template`.
    ///
    /// - `{{tool}}` becomes the client-visible name of `tool`.
    /// - `{{?tool}}A{{/}}` keeps `A` only when `tool` is exposed;
    ///   `{{?tool}}A{{:}}B{{/}}` keeps `B` otherwise. Blocks may nest.
    ///
    /// A tag that names no tool, or a `{{:}}` or `{{/}}` outside a block, is
    /// kept verbatim.
    pub(crate) fn render(self, template: &str) -> String {
        let mut out = String::with_capacity(template.len());
        let mut blocks: Vec<Branch> = Vec::new();
        let mut rest = template;
        while let Some((before, after_open)) = rest.split_once("{{") {
            let Some((tag, after_tag)) = after_open.split_once("}}") else {
                break;
            };
            let emits = blocks.iter().all(|branch| branch.emits());
            if emits {
                out.push_str(before);
            }
            match self.apply_tag(tag, &mut blocks) {
                Tag::Name(name) if emits => out.push_str(&name),
                Tag::Unknown if emits => {
                    out.push_str("{{");
                    out.push_str(tag);
                    out.push_str("}}");
                }
                Tag::Name(_) | Tag::Unknown | Tag::Block => {}
            }
            rest = after_tag;
        }
        if blocks.iter().all(|branch| branch.emits()) {
            out.push_str(rest);
        }
        out
    }

    fn apply_tag(self, tag: &str, blocks: &mut Vec<Branch>) -> Tag {
        match tag {
            "/" => blocks.pop().map_or(Tag::Unknown, |_| Tag::Block),
            ":" => blocks.last_mut().map_or(Tag::Unknown, |top| {
                *top = top.flipped();
                Tag::Block
            }),
            _ => tag.strip_prefix('?').map_or_else(
                || McpTool::from_name(tag).map_or(Tag::Unknown, |tool| Tag::Name(self.name(tool))),
                |name| {
                    McpTool::from_name(name).map_or(Tag::Unknown, |tool| {
                        blocks.push(if self.exposes(tool) {
                            Branch::Exposed
                        } else {
                            Branch::Hidden
                        });
                        Tag::Block
                    })
                },
            ),
        }
    }
}

/// One `{{...}}` tag of a template.
enum Tag {
    /// A tool placeholder, with the name to emit.
    Name(String),
    /// A block opener, `{{:}}` or closer, already applied.
    Block,
    /// Not a tag of this grammar: kept verbatim.
    Unknown,
}

/// The side of a `{{?tool}}` block the renderer is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Branch {
    /// Emitted.
    Exposed,
    /// Skipped.
    Hidden,
}

impl Branch {
    const fn emits(self) -> bool {
        matches!(self, Self::Exposed)
    }

    const fn flipped(self) -> Self {
        match self {
            Self::Exposed => Self::Hidden,
            Self::Hidden => Self::Exposed,
        }
    }
}

/// How widely a tool is usable across the languages in the report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum ToolCoverage {
    /// Supported for every listed language.
    All,
    /// Supported for some listed languages but not all.
    #[serde(rename = "some")]
    Partial,
    /// Supported for no listed language (or nothing is configured).
    #[serde(rename = "none")]
    Unsupported,
    /// Not supported anywhere yet, but a server is still initializing or
    /// starts on demand.
    Unknown,
    /// Answered by mcpls itself; independent of language servers.
    Always,
}

impl ToolCoverage {
    fn from_routes<'a>(routes: impl Iterator<Item = &'a RouteSupport>) -> Self {
        let (mut total, mut supported, mut initializing) = (0_usize, 0_usize, false);
        for route in routes {
            total = total.saturating_add(1);
            match route {
                RouteSupport::Supported { .. } | RouteSupport::PushOnly { .. } => {
                    supported = supported.saturating_add(1);
                }
                // A server that has not started has no known capabilities yet.
                RouteSupport::Initializing
                | RouteSupport::NotStarted {
                    reason: NotStartedReason::OnDemand,
                    ..
                } => initializing = true,
                RouteSupport::CapabilityNotAdvertised { .. }
                | RouteSupport::NotStarted {
                    reason: NotStartedReason::FailedToStart | NotStartedReason::Refused,
                    ..
                }
                | RouteSupport::NoServer => {}
            }
        }
        if total == 0 {
            Self::Unsupported
        } else if supported == total {
            Self::All
        } else if supported > 0 {
            Self::Partial
        } else if initializing {
            Self::Unknown
        } else {
            Self::Unsupported
        }
    }
}

/// One route as the report spells it: the wire shape of [`RouteSupport`] and
/// [`MemberSupport`], where a fan-out member's server is optional so both
/// serialize alike.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
enum RouteStatus {
    /// The routed server is registered and advertises the tool's capability.
    Supported {
        /// The routed server.
        server: ServerId,
    },
    /// Registered and publishing diagnostics without a pull provider: answers come from the push cache.
    PushOnly {
        /// The routed server.
        server: ServerId,
    },
    /// Registered but does not advertise the capability.
    CapabilityNotAdvertised {
        /// The routed server.
        server: ServerId,
        /// The capability the server does not advertise.
        capability: Capability,
    },
    /// The routed server is still initializing, or its capabilities are unknown.
    Initializing {
        /// Set for fan-out members only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(with = "ServerId")]
        server: Option<ServerId>,
    },
    /// Failed to start or died; this check does not restart it.
    Unavailable {
        /// The server.
        server: ServerId,
    },
    /// The server never started, so calls fail.
    NotStarted {
        /// The server.
        server: ServerId,
        /// Why it is not running.
        reason: NotStartedReason,
        /// The call's error, or a pointer to it.
        message: String,
    },
    /// No server is routed for this tool.
    NoServer,
}

impl From<&RouteSupport> for RouteStatus {
    fn from(support: &RouteSupport) -> Self {
        match support {
            RouteSupport::Supported { server } => Self::Supported {
                server: server.clone(),
            },
            RouteSupport::PushOnly { server } => Self::PushOnly {
                server: server.clone(),
            },
            RouteSupport::CapabilityNotAdvertised { server, capability } => {
                Self::CapabilityNotAdvertised {
                    server: server.clone(),
                    capability: *capability,
                }
            }
            RouteSupport::Initializing => Self::Initializing { server: None },
            RouteSupport::NotStarted {
                server,
                reason,
                message,
            } => Self::NotStarted {
                server: server.clone(),
                reason: *reason,
                message: message.clone(),
            },
            RouteSupport::NoServer => Self::NoServer,
        }
    }
}

impl From<&MemberSupport> for RouteStatus {
    fn from(member: &MemberSupport) -> Self {
        let server = member.server().clone();
        match member.status() {
            MemberStatus::Supported => Self::Supported { server },
            MemberStatus::CapabilityNotAdvertised { capability } => Self::CapabilityNotAdvertised {
                server,
                capability: *capability,
            },
            MemberStatus::Initializing => Self::Initializing {
                server: Some(server),
            },
            MemberStatus::Unavailable => Self::Unavailable { server },
            MemberStatus::OnDemand => Self::NotStarted {
                message: crate::error::Error::ServerNotStarted {
                    server_id: server.clone(),
                }
                .to_string(),
                server,
                reason: NotStartedReason::OnDemand,
            },
        }
    }
}

/// The languages of one tool that share an identical [`RouteSupport`].
#[derive(Debug, PartialEq, Eq, Serialize)]
pub(super) struct LanguageGroup {
    languages: Vec<LanguageId>,
    #[serde(flatten)]
    support: RouteStatus,
}

/// The routes of one tool in the report.
///
/// Serializes as a flat array in both variants: document routes are grouped
/// by identical support (`languages` lists the members), a workspace route has
/// no language and is a single element without `languages`.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ToolRoutes {
    /// Per-document tool: languages grouped by identical support, in
    /// first-seen order over the sorted languages.
    Document(Vec<LanguageGroup>),
    /// Workspace-wide tool: its one route.
    Workspace(RouteSupport),
    /// Workspace-wide tool asked of several servers: one route per server, in
    /// config order.
    FanOut(Vec<MemberSupport>),
}

impl ToolRoutes {
    /// Group `routes` (one per language) by identical support, keeping the
    /// order in which each distinct support is first seen.
    fn grouped(routes: Vec<(LanguageId, RouteSupport)>) -> Self {
        let mut groups: Vec<LanguageGroup> = Vec::new();
        for (language, support) in routes {
            let support = RouteStatus::from(&support);
            match groups.iter_mut().find(|group| group.support == support) {
                Some(group) => group.languages.push(language),
                None => groups.push(LanguageGroup {
                    languages: vec![language],
                    support,
                }),
            }
        }
        Self::Document(groups)
    }
}

/// One route of a tool: the languages that share this support status.
///
/// The languages are absent for workspace-wide tools.
#[derive(JsonSchema)]
#[expect(
    dead_code,
    reason = "describes the wire shape for schema generation only"
)]
struct RouteShape {
    #[serde(skip_serializing_if = "Option::is_none")]
    languages: Option<Vec<LanguageId>>,
    #[serde(flatten)]
    support: RouteStatus,
}

impl JsonSchema for ToolRoutes {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("ToolRoutes")
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        <Vec<RouteShape>>::json_schema(generator)
    }
}

impl Serialize for ToolRoutes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Document(groups) => serializer.collect_seq(groups),
            Self::Workspace(support) => {
                serializer.collect_seq(std::iter::once(RouteStatus::from(support)))
            }
            Self::FanOut(members) => serializer.collect_seq(members.iter().map(RouteStatus::from)),
        }
    }
}

/// One tool in the report.
#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ToolEntry {
    name: String,
    coverage: ToolCoverage,
    #[serde(skip_serializing_if = "Option::is_none")]
    routes: Option<ToolRoutes>,
}

/// The `get_tool_support` response.
#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ToolSupportReport {
    languages: Vec<LanguageId>,
    tools: Vec<ToolEntry>,
}

impl ToolSupportReport {
    /// Build the report over `languages` (the domain of every per-document
    /// tool) from `snapshot`, listing the tools `mcp` exposes under the names
    /// clients see.
    pub(super) fn build(
        snapshot: &ToolSupportSnapshot,
        languages: &[LanguageId],
        mcp: &McpConfig,
    ) -> Self {
        let mut tools: Vec<ToolEntry> = McpTool::ALL
            .iter()
            .filter(|tool| mcp.exposes(**tool))
            .map(|tool| {
                let spec = tool.spec();
                let (coverage, routes) = match spec.backend {
                    ToolBackend::Local => (ToolCoverage::Always, None),
                    ToolBackend::Document(kind) => {
                        let routes: Vec<_> = languages
                            .iter()
                            .flat_map(|language| {
                                snapshot
                                    .document_supports(language, kind, tool.capability())
                                    .into_iter()
                                    .map(|support| (language.clone(), support))
                            })
                            .collect();
                        let coverage = ToolCoverage::from_routes(routes.iter().map(|(_, s)| s));
                        let push_only = routes
                            .iter()
                            .any(|(_, s)| matches!(s, RouteSupport::PushOnly { .. }));
                        (
                            coverage,
                            (coverage != ToolCoverage::All || push_only)
                                .then(|| ToolRoutes::grouped(routes)),
                        )
                    }
                    ToolBackend::Workspace(kind) => {
                        let support = snapshot.workspace_support(kind);
                        let coverage = ToolCoverage::from_routes(std::iter::once(&support));
                        let members = snapshot.workspace_members(kind);
                        let routes = if members.is_empty() {
                            (coverage != ToolCoverage::All)
                                .then_some(ToolRoutes::Workspace(support))
                        } else {
                            Some(ToolRoutes::FanOut(members))
                        };
                        (coverage, routes)
                    }
                };
                ToolEntry {
                    name: prefixed_tool_name(mcp.tool_prefix.as_ref(), spec.name),
                    coverage,
                    routes,
                }
            })
            .collect();
        state_each_failure_once(&mut tools);
        Self {
            languages: languages.to_vec(),
            tools,
        }
    }
}

/// Keeps each start failure message only on the first tool that reports it;
/// later routes name that tool instead, since one unstarted server otherwise
/// repeats its whole message for every tool.
fn state_each_failure_once(tools: &mut [ToolEntry]) {
    let mut stated: HashMap<String, String> = HashMap::new();
    for tool in tools {
        let Some(routes) = &mut tool.routes else {
            continue;
        };
        for message in routes.failure_messages() {
            // Equal messages mean equal routes, which one tool has already grouped.
            match stated.entry(message.clone()) {
                Entry::Occupied(first) => {
                    *message = format!("same message as under `{}`", first.get());
                }
                Entry::Vacant(slot) => {
                    slot.insert(tool.name.clone());
                }
            }
        }
    }
}

// Languages and tool names come from configuration; only the start failure
// messages can carry a server's own text.
impl ServerText for ToolSupportReport {
    fn redact_server_text(&mut self, redactions: &Redactions) {
        let Self {
            languages: _,
            tools,
        } = self;
        for tool in tools {
            let ToolEntry {
                name: _,
                coverage: _,
                routes,
            } = tool;
            routes.redact_server_text(redactions);
        }
    }
}

impl ToolRoutes {
    /// The start failure messages, the only server-derived text in a report;
    /// fan-out members carry none.
    fn failure_messages(&mut self) -> Vec<&mut String> {
        match self {
            Self::Document(groups) => groups
                .iter_mut()
                .filter_map(|group| match &mut group.support {
                    RouteStatus::NotStarted { message, .. } => Some(message),
                    _ => None,
                })
                .collect(),
            Self::Workspace(RouteSupport::NotStarted { message, .. }) => vec![message],
            Self::Workspace(_) | Self::FanOut(_) => Vec::new(),
        }
    }
}

impl ServerText for ToolRoutes {
    fn redact_server_text(&mut self, redactions: &Redactions) {
        for message in self.failure_messages() {
            redactions.redact_in_place(message);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use super::*;
    use crate::bridge::{Translator, WorkspaceRoots};
    use crate::config::{
        FileExtension, LspServerConfig, PositionEncodings, ServerCommand, ServerId, StartPolicy,
        ToolRouter,
    };
    use crate::error::{Error, ServerSpawnFailure, StartupFailure, UntrustedRefusal};
    use crate::lsp::ServerInitConfig;

    fn supported() -> RouteSupport {
        RouteSupport::Supported {
            server: ServerId::from_static("s"),
        }
    }

    #[test]
    fn coverage_distinguishes_all_some_none_unknown() {
        let missing = RouteSupport::NoServer;
        assert_eq!(
            ToolCoverage::from_routes([].iter()),
            ToolCoverage::Unsupported
        );
        assert_eq!(
            ToolCoverage::from_routes([supported(), supported()].iter()),
            ToolCoverage::All
        );
        assert_eq!(
            ToolCoverage::from_routes([supported(), missing.clone()].iter()),
            ToolCoverage::Partial
        );
        assert_eq!(
            ToolCoverage::from_routes([supported(), RouteSupport::Initializing].iter()),
            ToolCoverage::Partial
        );
        assert_eq!(
            ToolCoverage::from_routes([missing.clone(), RouteSupport::Initializing].iter()),
            ToolCoverage::Unknown
        );
        assert_eq!(
            ToolCoverage::from_routes([missing, RouteSupport::NoServer].iter()),
            ToolCoverage::Unsupported
        );
    }

    fn lazy_config(name: &'static str) -> LspServerConfig {
        let mut config = LspServerConfig::rust_analyzer();
        config.name = Some(ServerId::from_static(name));
        config.start = StartPolicy::OnDemand;
        config
    }

    fn translator_for(configs: &[&LspServerConfig]) -> Arc<Translator> {
        Translator::builder()
            .with_extensions(HashMap::from([(
                FileExtension::from_static("rs"),
                LanguageId::from_static("rust"),
            )]))
            .with_router(ToolRouter::from_configs(configs.iter().copied()).unwrap())
            .build()
    }

    async fn make_dormant(translator: &Translator, config: &LspServerConfig) {
        translator
            .register_dormant(ServerInitConfig::new(
                config.clone(),
                WorkspaceRoots::default(),
                PositionEncodings::DEFAULT,
                Arc::default(),
            ))
            .await;
    }

    fn report_of(translator: &Translator) -> serde_json::Value {
        let snapshot = translator.tool_support_snapshot();
        let report =
            ToolSupportReport::build(&snapshot, &snapshot.languages(), &McpConfig::default());
        serde_json::to_value(report).unwrap()["tools"].clone()
    }

    fn entries(report: &serde_json::Value, document: bool) -> Vec<&serde_json::Value> {
        report
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| {
                let tool = McpTool::ALL
                    .into_iter()
                    .find(|tool| entry["name"] == tool.name())
                    .unwrap();
                match tool.spec().backend {
                    ToolBackend::Document(_) => document,
                    ToolBackend::Workspace(_) => !document,
                    ToolBackend::Local => false,
                }
            })
            .collect()
    }

    #[tokio::test]
    async fn a_language_served_only_by_a_dormant_server_is_unknown_not_none() {
        let config = lazy_config("lazy");
        let translator = translator_for(&[&config]);
        make_dormant(&translator, &config).await;

        let report = report_of(&translator);

        for entry in entries(&report, true)
            .into_iter()
            .chain(entries(&report, false))
        {
            assert_eq!(entry["coverage"], "unknown", "{entry}");
            let route = &entry["routes"][0];
            assert_eq!(route["status"], "not_started", "{entry}");
            assert_eq!(route["reason"], "on_demand", "{entry}");
            assert_eq!(route["server"], "lazy", "{entry}");
        }
    }

    #[tokio::test]
    async fn the_not_started_message_names_no_tool_under_a_prefix() {
        let config = lazy_config("lazy");
        let translator = translator_for(&[&config]);
        make_dormant(&translator, &config).await;
        let mcp = mcp("tool_prefix = \"p\"");

        let snapshot = translator.tool_support_snapshot();
        let report = ToolSupportReport::build(&snapshot, &snapshot.languages(), &mcp);
        let text = serde_json::to_string(&report).unwrap();

        assert!(
            text.contains("starts on demand and is not running"),
            "{text}"
        );
        for tool in McpTool::ALL {
            assert!(
                !text
                    .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
                    .any(|word| word == tool.name()),
                "bare `{}` in {text}",
                tool.name()
            );
        }
    }

    #[tokio::test]
    async fn a_language_whose_only_server_failed_stays_none() {
        let config = lazy_config("broken");
        let translator = translator_for(&[&config]);
        translator.set_expected_servers(HashSet::from([config.id()]));
        translator.settle_failed(&ServerSpawnFailure {
            server_id: config.id(),
            language_id: config.language_id.clone(),
            command: config.command.server_command().clone(),
            reason: StartupFailure::InitTaskPanicked,
        });

        let report = report_of(&translator);

        for entry in entries(&report, true) {
            assert_eq!(entry["coverage"], "none", "{entry}");
        }
    }

    #[tokio::test]
    async fn a_workspace_tool_fanned_out_over_dormant_servers_is_unknown() {
        let first = lazy_config("first");
        let mut second = lazy_config("second");
        second.language_id = LanguageId::from_static("python");
        let translator = translator_for(&[&first, &second]);
        make_dormant(&translator, &first).await;
        make_dormant(&translator, &second).await;

        let report = report_of(&translator);

        let [search] = entries(&report, false).try_into().unwrap();
        assert_eq!(search["coverage"], "unknown", "{search}");
        assert_eq!(search["routes"].as_array().unwrap().len(), 2, "{search}");
    }

    #[test]
    fn a_supported_route_beside_a_dormant_one_is_partial() {
        let dormant = RouteSupport::NotStarted {
            server: ServerId::from_static("lazy"),
            reason: NotStartedReason::OnDemand,
            message: String::new(),
        };

        assert_eq!(
            ToolCoverage::from_routes([supported(), dormant].iter()),
            ToolCoverage::Partial
        );
    }

    #[test]
    fn coverage_serializes_to_spec_names() {
        let names: Vec<String> = [
            ToolCoverage::All,
            ToolCoverage::Partial,
            ToolCoverage::Unsupported,
            ToolCoverage::Unknown,
            ToolCoverage::Always,
        ]
        .iter()
        .map(|c| {
            serde_json::to_value(c)
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
        assert_eq!(names, ["all", "some", "none", "unknown", "always"]);
    }

    #[test]
    fn test_unstarted_servers_state_their_failure_once() {
        let languages: Vec<LanguageId> = ["rust", "python", "typescript", "go"]
            .into_iter()
            .map(LanguageId::from_static)
            .collect();
        let ids = ["rust", "pyright", "tsserver", "gopls"].map(ServerId::from_static);
        let translator = Translator::builder()
            .with_router(ToolRouter::catch_all(
                ids.iter().cloned().zip(languages.iter().cloned()),
            ))
            .build();
        let failures: Vec<ServerSpawnFailure> = ids
            .iter()
            .zip(&languages)
            .map(|(id, language)| ServerSpawnFailure {
                server_id: id.clone(),
                language_id: language.clone(),
                command: ServerCommand::from_static("server"),
                reason: StartupFailure::RefusedUntrustedWorkspace(UntrustedRefusal::NotAllowed {
                    builtin: None,
                }),
            })
            .collect();
        translator.record_startup_failures(&failures);
        translator.rebind_router_to_settled();

        let report = ToolSupportReport::build(
            &translator.tool_support_snapshot(),
            &languages,
            &McpConfig::default(),
        );
        let json = serde_json::to_string(&report).unwrap();

        for failure in &failures {
            let full = Error::ServerFailedToStart(Box::new(failure.clone())).to_string();
            assert_eq!(json.matches(&full).count(), 1, "{full}");
        }
        assert!(json.contains("same message as under `get_hover`"), "{json}");
        assert!(json.len() < 17 * 1024, "{} bytes", json.len());
    }

    #[test]
    fn tool_names_are_unique() {
        let mut names: Vec<&str> = McpTool::ALL.iter().map(|t| t.name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), McpTool::ALL.len());
    }

    #[test]
    fn prefixed_tool_name_joins_with_underscore() {
        let prefix: ToolPrefix = "optics".parse().unwrap();
        assert_eq!(
            prefixed_tool_name(Some(&prefix), "get_hover"),
            "optics_get_hover"
        );
        assert_eq!(prefixed_tool_name(None, "get_hover"), "get_hover");
    }

    #[test]
    fn document_routes_group_identical_support_in_first_seen_order() {
        let none = RouteSupport::NoServer;
        let routes = ToolRoutes::grouped(vec![
            (LanguageId::from_static("c"), none.clone()),
            (LanguageId::from_static("go"), supported()),
            (LanguageId::from_static("java"), none),
            (LanguageId::from_static("rust"), supported()),
        ]);
        assert_eq!(
            serde_json::to_value(&routes).unwrap(),
            serde_json::json!([
                {"languages": ["c", "java"], "status": "no_server"},
                {"languages": ["go", "rust"], "status": "supported", "server": "s"},
            ])
        );
    }

    #[test]
    fn push_only_route_serializes_as_push_only_with_its_server() {
        let push_only = RouteSupport::PushOnly {
            server: ServerId::from_static("ts"),
        };
        assert_eq!(
            serde_json::to_value(RouteStatus::from(&push_only)).unwrap(),
            serde_json::json!({"status": "push_only", "server": "ts"})
        );
        assert_eq!(
            ToolCoverage::from_routes([&push_only].into_iter()),
            ToolCoverage::All
        );
    }

    fn conforms(
        root: &serde_json::Value,
        schema: &serde_json::Value,
        value: &serde_json::Value,
    ) -> bool {
        if let Some(target) = schema["$ref"].as_str() {
            let name = target.trim_start_matches("#/$defs/");
            return conforms(root, &root["$defs"][name], value);
        }
        if schema["type"] == "null" && !value.is_null() {
            return false;
        }
        for keyword in ["oneOf", "anyOf"] {
            if let Some(branches) = schema[keyword].as_array()
                && !branches.iter().any(|branch| conforms(root, branch, value))
            {
                return false;
            }
        }
        if let (Some(object), Some(required)) = (value.as_object(), schema["required"].as_array())
            && !required
                .iter()
                .all(|key| key.as_str().is_some_and(|key| object.contains_key(key)))
        {
            return false;
        }
        if let (Some(object), Some(properties)) =
            (value.as_object(), schema["properties"].as_object())
            && !properties.iter().all(|(key, property)| {
                object
                    .get(key)
                    .is_none_or(|child| conforms(root, property, child))
            })
        {
            return false;
        }
        match (value.as_array(), schema.get("items")) {
            (Some(items), Some(item_schema)) => {
                items.iter().all(|item| conforms(root, item_schema, item))
            }
            _ => true,
        }
    }

    #[test]
    fn serialized_report_conforms_to_the_published_output_schema() {
        let tool = crate::mcp::server::McplsServer::build_tool_router(&McpConfig::default())
            .list_all()
            .into_iter()
            .find(|tool| tool.name == "get_tool_support")
            .unwrap();
        let schema = serde_json::Value::Object((*tool.output_schema.unwrap()).clone());
        let entry = |name: &str, routes| ToolEntry {
            name: name.to_owned(),
            coverage: ToolCoverage::Partial,
            routes: Some(routes),
        };
        let member = MemberSupport::new(ServerId::from_static("s"), MemberStatus::Supported);
        let report = ToolSupportReport {
            languages: vec![LanguageId::from_static("rust")],
            tools: vec![
                entry(
                    "document",
                    ToolRoutes::Document(vec![LanguageGroup {
                        languages: vec![LanguageId::from_static("rust")],
                        support: RouteStatus::from(&RouteSupport::NoServer),
                    }]),
                ),
                entry("workspace", ToolRoutes::Workspace(RouteSupport::NoServer)),
                entry("fan_out", ToolRoutes::FanOut(vec![member])),
            ],
        };
        let value = serde_json::to_value(&report).unwrap();
        assert!(conforms(&schema, &schema, &value), "{value}\n{schema}");
    }

    #[test]
    fn workspace_route_serializes_without_languages() {
        assert_eq!(
            serde_json::to_value(ToolRoutes::Workspace(RouteSupport::NoServer)).unwrap(),
            serde_json::json!([{"status": "no_server"}])
        );
    }

    #[test]
    fn fan_out_routes_serialize_one_entry_per_server_without_languages() {
        let member = |server: &'static str, status| {
            MemberSupport::new(ServerId::from_static(server), status)
        };
        let routes = ToolRoutes::FanOut(vec![
            member("s", MemberStatus::Supported),
            member("b", MemberStatus::Initializing),
            member("c", MemberStatus::Unavailable),
            member(
                "d",
                MemberStatus::CapabilityNotAdvertised {
                    capability: Capability::WorkspaceSymbols,
                },
            ),
        ]);
        assert_eq!(
            serde_json::to_value(&routes).unwrap(),
            serde_json::json!([
                {"status": "supported", "server": "s"},
                {"status": "initializing", "server": "b"},
                {"status": "unavailable", "server": "c"},
                {
                    "status": "capability_not_advertised",
                    "server": "d",
                    "capability": "workspaceSymbolProvider",
                },
            ])
        );
    }

    #[test]
    fn an_anonymous_initializing_route_omits_the_server() {
        assert_eq!(
            serde_json::to_value(RouteStatus::from(&RouteSupport::Initializing)).unwrap(),
            serde_json::json!({"status": "initializing"})
        );
    }

    fn mcp(toml: &str) -> McpConfig {
        toml::from_str(toml).unwrap()
    }

    #[test]
    fn render_spells_names_under_the_prefix() {
        let config = mcp("tool_prefix = \"p\"");

        assert_eq!(
            ToolNames::of(&config).render("use `{{get_hover}}`"),
            "use `p_get_hover`"
        );
        assert_eq!(
            ToolNames::default().render("use `{{get_hover}}`"),
            "use `get_hover`"
        );
    }

    #[test]
    fn render_keeps_a_block_only_while_its_tool_is_exposed() {
        let template = "a{{?restart_server}}, {{restart_server}}{{:}}, none{{/}}.";
        let hidden = mcp("tools = { disabled = [\"restart_server\"] }");

        assert_eq!(ToolNames::default().render(template), "a, restart_server.");
        assert_eq!(ToolNames::of(&hidden).render(template), "a, none.");
    }

    #[test]
    fn render_handles_nested_blocks() {
        let template = "{{?get_hover}}{{?get_definition}}both{{:}}hover{{/}}{{:}}{{?get_definition}}definition{{:}}neither{{/}}{{/}}";
        let cases = [
            ("tools = { disabled = [] }", "both"),
            ("tools = { disabled = [\"get_definition\"] }", "hover"),
            ("tools = { disabled = [\"get_hover\"] }", "definition"),
            (
                "tools = { disabled = [\"get_hover\", \"get_definition\"] }",
                "neither",
            ),
        ];
        for (toml, expected) in cases {
            let config = mcp(toml);
            assert_eq!(ToolNames::of(&config).render(template), expected, "{toml}");
        }
    }

    #[test]
    fn render_keeps_unknown_and_stray_tags_verbatim() {
        let text = "{{nope}} {{:}} {{/}} {{?nope}} {{unclosed";

        assert_eq!(ToolNames::default().render(text), text);
    }
}
