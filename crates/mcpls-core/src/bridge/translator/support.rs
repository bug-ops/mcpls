//! Advisory per-tool support snapshot behind the `get_tool_support` MCP tool.
//!
//! The snapshot answers "would a call to this tool be dispatched to a server
//! that advertises its capability?" through the same pure decision functions
//! enforcement uses ([`lookup_route`], [`lookup_workspace_route`]) and the
//! same per-capability predicate ([`Capability::is_supported`], folded into a
//! [`CapabilitySet`] per server), so the report and the per-call
//! `require_capability` gate cannot drift apart. `require_capability` stays
//! the authoritative enforcement point.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use lsp_types::ServerCapabilities;
use schemars::JsonSchema;
use serde::Serialize;

use super::Translator;
use super::pull_support::PullSupport;
use super::routing::{
    Capability, FanOutMembers, LanguageCandidates, MemberPresence, RouteLookup,
    WorkspaceRouteLookup, configured_failure, is_untrusted_refusal, lookup_route,
    lookup_workspace_route, workspace_fan_out_members,
};
use super::servers::IdleState;
use crate::bridge::ClientPath;
use crate::config::{LanguageId, LanguageMap, RouteTable, ServerId, ToolKind, ToolRouter};
use crate::error::{Error, ErrorChain, Result, ServerSpawnFailure, StartupFailure};
use crate::util::{Flag, FlagSet, lock_std};

/// Whether one route of a tool would be dispatched to a capable server.
///
/// `Supported` means "will be dispatched", not "will succeed": push-only
/// diagnostics, respawn backoff and indexing can still fail the call. A route
/// is anonymous about servers it does not dispatch to; the servers of a
/// fanned-out tool are described by [`MemberSupport`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RouteSupport {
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
    Initializing,
    /// The server that would have served the tool never started, so the live
    /// router no longer routes to it.
    NotStarted {
        /// The server.
        server: ServerId,
        /// Why it is not running.
        reason: NotStartedReason,
        /// The text a call to the tool fails with.
        message: String,
    },
    /// No server is routed for this tool.
    NoServer,
}

/// Why a configured server of a route is not running.
///
/// # Examples
///
/// ```
/// use mcpls_core::bridge::NotStartedReason;
///
/// let wire = serde_json::to_string(&NotStartedReason::FailedToStart)?;
/// assert_eq!(wire, r#""failed_to_start""#);
/// # Ok::<(), serde_json::Error>(())
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NotStartedReason {
    /// Spawning or initializing it failed.
    FailedToStart,
    /// Untrusted-workspace mode refused to start it.
    Refused,
    /// It starts on the first call that needs it.
    OnDemand,
}

impl From<&StartupFailure> for NotStartedReason {
    fn from(failure: &StartupFailure) -> Self {
        match failure {
            StartupFailure::Spawn(_)
            | StartupFailure::InitTaskPanicked
            | StartupFailure::OnDemandStartFailed(_) => Self::FailedToStart,
            StartupFailure::RefusedUntrustedWorkspace(_) => Self::Refused,
        }
    }
}

/// One server of a fanned-out workspace tool and what it would do for it.
///
/// Unlike a [`RouteSupport`], a member always names its server and can be
/// unavailable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberSupport {
    server: ServerId,
    status: MemberStatus,
}

impl MemberSupport {
    /// The member `server` with `status`.
    #[must_use]
    pub const fn new(server: ServerId, status: MemberStatus) -> Self {
        Self { server, status }
    }

    /// The server this member stands for.
    #[must_use]
    pub const fn server(&self) -> &ServerId {
        &self.server
    }

    /// What a call would do for the server.
    #[must_use]
    pub const fn status(&self) -> &MemberStatus {
        &self.status
    }
}

/// What a fanned-out call would do for one server.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MemberStatus {
    /// The server is registered and advertises the tool's capability.
    Supported,
    /// Registered but does not advertise the capability.
    CapabilityNotAdvertised {
        /// The capability the server does not advertise.
        capability: Capability,
    },
    /// The server is still initializing, or its capabilities are unknown.
    Initializing,
    /// Failed to start or died; this check does not restart it.
    Unavailable,
    /// Starts on demand and is not running; a fanned-out call does not ask it.
    OnDemand,
}

/// Whether a registered server can serve a capability, before the route or
/// fan-out member that asks names it.
#[derive(Debug, Clone, Copy)]
enum Readiness {
    Ready,
    Missing(Capability),
    Initializing,
}

/// The set of [`Capability`] values one server advertises, one bit each.
///
/// Computed once per snapshot through [`Capability::is_supported`], so the
/// snapshot never clones a server's full `ServerCapabilities`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CapabilitySet(FlagSet<Capability>);

impl CapabilitySet {
    /// The capabilities `caps` advertises.
    pub fn of(caps: &ServerCapabilities) -> Self {
        Capability::ALL
            .into_iter()
            .filter(|capability| capability.is_supported(caps))
            .fold(Self::default(), |set, capability| {
                Self(set.0.with(capability))
            })
    }

    /// Whether `capability` is in the set.
    pub fn contains(self, capability: Capability) -> bool {
        self.0.contains(capability)
    }
}

impl Flag for Capability {
    fn bit(self) -> u32 {
        1 << self as u32
    }
}

/// A point-in-time copy of the registries needed to answer
/// [`RouteSupport`] queries without holding any `Translator` lock.
///
/// Dynamic capability registrations are invisible to both this snapshot and
/// `require_capability`; see `Translator::require_capability`.
#[derive(Debug)]
pub struct ToolSupportSnapshot {
    language_map: Arc<LanguageMap>,
    router: Arc<ToolRouter>,
    configured_router: Arc<ToolRouter>,
    /// Every recorded startup failure and refusal, sorted by server id.
    failures: Vec<ServerSpawnFailure>,
    expected: HashSet<ServerId>,
    dead: HashSet<ServerId>,
    running: HashMap<ServerId, RunningSupport>,
    registered: HashSet<ServerId>,
    /// Servers that start on demand and do not run.
    idle: HashMap<ServerId, IdleState>,
    /// The file the report is restricted to, if any.
    file: Option<ReportFile>,
}

/// The file a tool-support report is restricted to: its route is the one a
/// call on that file would take.
#[derive(Debug, Clone)]
pub struct ReportFile {
    language: LanguageId,
    /// The canonical path, which decides the routes of a `per_root` entry.
    path: PathBuf,
}

/// What a running server's capabilities and pull behavior allow, read in one
/// pass so an id never has one without the other.
#[derive(Debug, Clone, Copy)]
struct RunningSupport {
    caps: CapabilitySet,
    pull: PullSupport,
}

impl ToolSupportSnapshot {
    /// The same snapshot answering for `file` only, or unchanged for `None`.
    pub(crate) fn restricted_to(self, file: Option<ReportFile>) -> Self {
        Self { file, ..self }
    }

    /// The language of the file the report is restricted to. Otherwise every
    /// language a file can be detected as that reaches a configured
    /// route, sorted: a mapped language counts when it, or its React base
    /// language, has a server. A configured language no extension or name maps
    /// to is not listed, since no file can be routed to it.
    pub(crate) fn languages(&self) -> Vec<LanguageId> {
        if let Some(file) = &self.file {
            return vec![file.language.clone()];
        }
        let configured = self.router.configured_languages();
        let mut languages: Vec<LanguageId> = self
            .language_map
            .languages()
            .filter(|language| {
                LanguageCandidates::new((*language).clone())
                    .iter()
                    .any(|candidate| configured.contains(candidate))
            })
            .cloned()
            .collect();
        languages.sort_unstable();
        languages.dedup();
        languages
    }

    /// Support for a per-document `tool` on files of `language`, one entry per
    /// distinct route, gated on `capability` (`None` for an ungated tool). A
    /// tool that shares another tool's route but needs a different capability,
    /// such as `prepare_rename` on the `Rename` route, passes its own.
    pub(crate) fn document_supports(
        &self,
        language: &LanguageId,
        tool: ToolKind,
        capability: Option<Capability>,
    ) -> Vec<RouteSupport> {
        if let Some(file) = &self.file {
            let routes = self.router.table_for(&file.path);
            let configured = self.configured_router.table_for(&file.path);
            return vec![self.document_support_gated(
                (routes, configured),
                language,
                tool,
                capability,
            )];
        }
        let candidates = LanguageCandidates::new(language.clone());
        let route_of = |table: &RouteTable| {
            candidates
                .iter()
                .find_map(|lang| table.resolve(lang, tool).cloned())
        };
        let mut seen = Vec::new();
        self.router
            .tables()
            .zip(self.configured_router.tables())
            .filter(|&(routes, configured)| {
                let route = (route_of(routes), route_of(configured));
                let new = !seen.contains(&route);
                if new {
                    seen.push(route);
                }
                new
            })
            .map(|tables| self.document_support_gated(tables, language, tool, capability))
            .collect()
    }

    /// Support for a per-document `tool` on files of `language`, gated on the
    /// tool's primary capability.
    #[cfg(test)]
    pub(crate) fn document_support(&self, language: &LanguageId, tool: ToolKind) -> RouteSupport {
        self.document_supports(language, tool, Capability::for_tool(tool))
            .swap_remove(0)
    }

    /// Support of one route, see [`Self::document_supports`].
    fn document_support_gated(
        &self,
        (routes, configured): (&RouteTable, &RouteTable),
        language: &LanguageId,
        tool: ToolKind,
        capability: Option<Capability>,
    ) -> RouteSupport {
        let lookup = lookup_route(
            &LanguageCandidates::new(language.clone()),
            |lang| routes.resolve(lang, tool).cloned(),
            |id| self.registered.contains(id).then_some(()),
            |id| self.expected.contains(id),
            |id| self.idle.get(id).copied(),
            |lang| {
                routes
                    .catch_all_for(lang)
                    .filter(|id| self.expected.contains(*id))
                    .cloned()
            },
            |id| self.failure(id).cloned(),
        );
        match lookup {
            RouteLookup::Registered(server, ()) => {
                match (tool, self.readiness(&server, capability)) {
                    (ToolKind::Diagnostics, Readiness::Ready)
                        if self.answers_from_push_cache(&server) =>
                    {
                        RouteSupport::PushOnly { server }
                    }
                    (_, readiness) => Self::route(server, readiness),
                }
            }
            RouteLookup::Initializing(_) | RouteLookup::Dormant(_, IdleState::Starting) => {
                RouteSupport::Initializing
            }
            RouteLookup::Dormant(server, IdleState::Dormant | IdleState::Stopping) => {
                Self::on_demand(server)
            }
            RouteLookup::Failed(failure) => Self::not_started(&failure),
            RouteLookup::Unrouted => configured_failure(
                configured,
                &LanguageCandidates::new(language.clone()),
                tool,
                |id| self.failure(id),
            )
            .map_or(RouteSupport::NoServer, Self::not_started),
            RouteLookup::Dangling { .. } => RouteSupport::NoServer,
        }
    }

    /// Support for a workspace-wide `tool` (no document, hence no language).
    ///
    /// With two or more eligible servers (the set the handler fans out over)
    /// the answer aggregates them; see [`Self::workspace_members`] for the
    /// per-server view.
    pub(crate) fn workspace_support(&self, tool: ToolKind) -> RouteSupport {
        if let Some(members) = self.fan_out_members(tool) {
            return Self::aggregate(&self.member_supports(tool, &members));
        }
        let lookup = lookup_workspace_route(
            || self.router.resolve_any(tool).cloned(),
            |id| self.registered.contains(id),
            |id| self.expected.contains(id),
            |id| self.idle.get(id).copied(),
            || self.expected.is_empty(),
        );
        match lookup {
            WorkspaceRouteLookup::Registered(server) => {
                let readiness = self.readiness(&server, Capability::for_tool(tool));
                Self::route(server, readiness)
            }
            WorkspaceRouteLookup::Initializing(_) | WorkspaceRouteLookup::AllInitializing => {
                RouteSupport::Initializing
            }
            WorkspaceRouteLookup::Dormant(server) => match self.idle.get(&server) {
                Some(IdleState::Starting) => RouteSupport::Initializing,
                _ => Self::on_demand(server),
            },
            WorkspaceRouteLookup::Dangling(_) => RouteSupport::NoServer,
            WorkspaceRouteLookup::NothingConfigured => self.nothing_started(tool),
            WorkspaceRouteLookup::NoClaimant => self
                .configured_claimant_failure(tool)
                .map_or(RouteSupport::NoServer, Self::not_started),
        }
    }

    fn failure(&self, id: &ServerId) -> Option<&ServerSpawnFailure> {
        self.failures
            .iter()
            .find(|failure| &failure.server_id == id)
    }

    fn configured_claimant_failure(&self, tool: ToolKind) -> Option<&ServerSpawnFailure> {
        self.failure(self.configured_router.resolve_any(tool).ok()?)
    }

    /// The route of a workspace `tool` when no server at all is running: the
    /// call then reports every failure at once.
    fn nothing_started(&self, tool: ToolKind) -> RouteSupport {
        self.configured_claimant_failure(tool)
            .or_else(|| self.failures.first())
            .map_or(RouteSupport::NoServer, |claimant| {
                Self::not_started_with(
                    claimant,
                    &Error::AllServersFailedToInit {
                        failures: self.failures.clone(),
                    },
                )
            })
    }

    fn not_started(failure: &ServerSpawnFailure) -> RouteSupport {
        Self::not_started_with(
            failure,
            &Error::ServerFailedToStart(Box::new(failure.clone())),
        )
    }

    /// Spells the message as the tool call's `error` renders it, so the two
    /// cannot drift apart. Redaction is applied to the report as a whole.
    fn not_started_with(failure: &ServerSpawnFailure, error: &Error) -> RouteSupport {
        RouteSupport::NotStarted {
            server: failure.server_id.clone(),
            reason: NotStartedReason::from(&failure.reason),
            message: ErrorChain(error).to_string(),
        }
    }

    /// Support of each server a fanned-out workspace `tool` asks, in config
    /// order, each naming its server; empty when the tool is not fanned out.
    pub(crate) fn workspace_members(&self, tool: ToolKind) -> Vec<MemberSupport> {
        self.fan_out_members(tool)
            .map_or_default(|members| self.member_supports(tool, &members))
    }

    fn fan_out_members(&self, tool: ToolKind) -> Option<FanOutMembers> {
        workspace_fan_out_members(
            &self.configured_router,
            tool,
            |id| self.failure(id).is_some_and(is_untrusted_refusal),
            |id| self.registered.contains(id),
            |id| self.expected.contains(id),
            |id| self.idle.get(id).copied(),
        )
    }

    /// The report of a server that starts on the first call that needs it.
    fn on_demand(server: ServerId) -> RouteSupport {
        let message = ErrorChain(&Error::ServerNotStarted {
            server_id: server.clone(),
        })
        .to_string();
        RouteSupport::NotStarted {
            server,
            reason: NotStartedReason::OnDemand,
            message,
        }
    }

    fn member_supports(&self, tool: ToolKind, members: &FanOutMembers) -> Vec<MemberSupport> {
        let capability = Capability::for_tool(tool);
        members
            .iter()
            .map(|(server, presence)| {
                let status = match presence {
                    MemberPresence::Registered if self.dead.contains(server) => {
                        MemberStatus::Unavailable
                    }
                    MemberPresence::Registered => match self.readiness(server, capability) {
                        Readiness::Ready => MemberStatus::Supported,
                        Readiness::Missing(capability) => {
                            MemberStatus::CapabilityNotAdvertised { capability }
                        }
                        Readiness::Initializing => MemberStatus::Initializing,
                    },
                    MemberPresence::Initializing => MemberStatus::Initializing,
                    MemberPresence::Absent => MemberStatus::Unavailable,
                    MemberPresence::Dormant => MemberStatus::OnDemand,
                };
                MemberSupport::new(server.clone(), status)
            })
            .collect()
    }

    /// The best support among fan-out members: the first server in config
    /// order that would be asked and advertises the capability, else
    /// initializing when any member is, else the first capability gap, else no
    /// server. An unavailable member counts as no server.
    fn aggregate(members: &[MemberSupport]) -> RouteSupport {
        let first = |wanted: fn(&MemberStatus) -> bool| {
            members.iter().find(|member| wanted(member.status()))
        };
        if let Some(member) = first(|status| matches!(status, MemberStatus::Supported)) {
            return RouteSupport::Supported {
                server: member.server().clone(),
            };
        }
        if first(|status| matches!(status, MemberStatus::Initializing)).is_some() {
            return RouteSupport::Initializing;
        }
        // A dormant member may well have the capability others lack.
        if let Some(member) = first(|status| matches!(status, MemberStatus::OnDemand)) {
            return Self::on_demand(member.server().clone());
        }
        members
            .iter()
            .find_map(|member| match member.status() {
                MemberStatus::CapabilityNotAdvertised { capability } => {
                    Some(RouteSupport::CapabilityNotAdvertised {
                        server: member.server().clone(),
                        capability: *capability,
                    })
                }
                MemberStatus::Supported
                | MemberStatus::Initializing
                | MemberStatus::Unavailable
                | MemberStatus::OnDemand => None,
            })
            .unwrap_or(RouteSupport::NoServer)
    }

    /// Whether `get_diagnostics` reads `server`'s push cache because it
    /// advertises no pull provider and has not shown that it answers pulls.
    fn answers_from_push_cache(&self, server: &ServerId) -> bool {
        matches!(
            self.running.get(server).map(|running| running.pull),
            Some(PullSupport::Probing | PullSupport::Unsupported)
        )
    }

    fn readiness(&self, server: &ServerId, capability: Option<Capability>) -> Readiness {
        let Some(RunningSupport { caps, .. }) = self.running.get(server) else {
            return Readiness::Initializing;
        };
        match capability {
            Some(capability) if !caps.contains(capability) => Readiness::Missing(capability),
            _ => Readiness::Ready,
        }
    }

    fn route(server: ServerId, readiness: Readiness) -> RouteSupport {
        match readiness {
            Readiness::Ready => RouteSupport::Supported { server },
            Readiness::Missing(capability) => {
                RouteSupport::CapabilityNotAdvertised { server, capability }
            }
            Readiness::Initializing => RouteSupport::Initializing,
        }
    }
}

impl Translator {
    /// Copy the registries `get_tool_support` reads: one `servers` guard, then
    /// one router clone. A server is a single slot, so a healthy server is
    /// seen as registered or expected, never as neither (which would be
    /// misreported as `no_server`), whatever registration or restart is
    /// doing at the same moment.
    pub(crate) fn tool_support_snapshot(&self) -> ToolSupportSnapshot {
        let mut servers = lock_std(&self.servers);
        let expected = servers.expected();
        let running: HashMap<ServerId, RunningSupport> = servers
            .running_servers()
            .map(|(id, server)| {
                (
                    id.clone(),
                    RunningSupport {
                        caps: CapabilitySet::of(server.capabilities()),
                        pull: servers.pull_support(id),
                    },
                )
            })
            .collect();
        let registered = servers
            .ids()
            .filter(|id| servers.client(id).is_some())
            .cloned()
            .collect();
        let dead = running
            .keys()
            .filter(|id| {
                servers
                    .server_mut(id)
                    .is_some_and(|server| matches!(server.is_dead(), Ok(true)))
            })
            .cloned()
            .collect();
        let failures = servers.failures();
        let idle = servers
            .ids()
            .filter_map(|id| Some((id.clone(), servers.idle_state(id)?)))
            .collect();
        drop(servers);
        // Read after the registry: a settlement writes the registry first and
        // the router after, so a router that is newer than the registry only
        // moves routes toward servers that are already registered or expected.
        let router = self.router_snapshot();
        ToolSupportSnapshot {
            language_map: Arc::clone(&self.language_map),
            router,
            configured_router: Arc::clone(&self.configured_router),
            failures,
            expected,
            dead,
            running,
            registered,
            idle,
            file: None,
        }
    }

    /// The file at `path` as a tool-support report is restricted to it, after
    /// workspace-root validation.
    ///
    /// # Errors
    ///
    /// Returns the same path-validation errors as every document tool.
    pub(crate) async fn report_file(&self, path: &ClientPath) -> Result<ReportFile> {
        let validated = self.validate_path(path).await?;
        Ok(ReportFile {
            language: self
                .language_candidates(validated.as_path())
                .language()
                .clone(),
            path: validated.into_path_buf(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use tempfile::TempDir;

    use super::super::testing::translator_with_capabilities;
    use super::*;
    use crate::config::{
        FileExtension, InstanceScope, LspServerConfig, RootAssignment, RootIndex, ServerCommand,
        ServerSettlement,
    };
    use crate::error::UntrustedRefusal;
    use crate::test_lsp::client_path;

    fn rust_language_map() -> Arc<LanguageMap> {
        Arc::new(LanguageMap::from(HashMap::from([(
            FileExtension::from_static("rs"),
            LanguageId::from_static("rust"),
        )])))
    }

    fn rust_caps(hover: bool) -> ServerCapabilities {
        ServerCapabilities {
            hover_provider: hover.then_some(lsp_types::HoverProvider::Bool(true)),
            ..Default::default()
        }
    }

    fn snapshot(
        registered: &[&str],
        expected: &[&str],
        caps: &[(&str, ServerCapabilities)],
    ) -> ToolSupportSnapshot {
        let ids = |names: &[&str]| names.iter().map(|n| ServerId::new(*n).unwrap()).collect();
        let router = Arc::new(ToolRouter::catch_all([(
            ServerId::from_static("rust"),
            LanguageId::from_static("rust"),
        )]));
        ToolSupportSnapshot {
            language_map: rust_language_map(),
            configured_router: Arc::clone(&router),
            router,
            failures: Vec::new(),
            expected: ids(expected),
            dead: HashSet::new(),
            running: caps
                .iter()
                .map(|(id, caps)| {
                    (
                        ServerId::new(*id).unwrap(),
                        RunningSupport {
                            caps: CapabilitySet::of(caps),
                            pull: PullSupport::Advertised,
                        },
                    )
                })
                .collect(),
            registered: ids(registered),
            idle: HashMap::new(),
            file: None,
        }
    }

    #[test]
    fn capability_tool_kind_round_trips() {
        for capability in Capability::ALL {
            if capability.is_primary() {
                assert_eq!(
                    Capability::for_tool(capability.tool_kind()),
                    Some(capability)
                );
            } else {
                assert_ne!(
                    Capability::for_tool(capability.tool_kind()),
                    Some(capability)
                );
            }
        }
        assert_eq!(Capability::for_tool(ToolKind::Diagnostics), None);
        for tool in ToolKind::ALL {
            let expected = usize::from(tool != ToolKind::Diagnostics);
            assert_eq!(
                Capability::ALL
                    .iter()
                    .filter(|c| c.tool_kind() == tool && c.is_primary())
                    .count(),
                expected,
                "{tool}"
            );
        }
    }

    /// #1144: each instance of a `per_root` entry has its own route, and a
    /// file takes the route of its root.
    #[test]
    fn a_per_root_entry_reports_the_route_of_each_instance() {
        let roots = [PathBuf::from("/w/one"), PathBuf::from("/w/two")];
        let ids = ["rust#1", "rust#2"];
        let configs = ids.map(|id| {
            let mut config = LspServerConfig::rust_analyzer();
            config.name = Some(ServerId::new(id).unwrap());
            config
        });
        let assignment = RootAssignment::new(&roots, &[RootIndex(0), RootIndex(1)]).unwrap();
        let scopes: Vec<InstanceScope> = InstanceScope::all(assignment).collect();
        let instances = configs.iter().zip(scopes.iter().map(Some));
        let router = Arc::new(ToolRouter::from_instances(instances, &roots).unwrap());
        let mut snapshot = snapshot(
            &ids,
            &ids,
            &[("rust#1", rust_caps(true)), ("rust#2", rust_caps(false))],
        );
        snapshot.router = Arc::clone(&router);
        snapshot.configured_router = router;
        let language = LanguageId::from_static("rust");
        let hover = |snapshot: &ToolSupportSnapshot| {
            snapshot.document_supports(
                &language,
                ToolKind::Hover,
                Capability::for_tool(ToolKind::Hover),
            )
        };
        let supported = RouteSupport::Supported {
            server: ServerId::from_static("rust#1"),
        };
        let unadvertised = RouteSupport::CapabilityNotAdvertised {
            server: ServerId::from_static("rust#2"),
            capability: Capability::Hover,
        };

        assert_eq!(hover(&snapshot), [supported, unadvertised.clone()]);
        snapshot.file = Some(ReportFile {
            language: language.clone(),
            path: roots[1].join("a.rs"),
        });
        assert_eq!(hover(&snapshot), [unadvertised]);
    }

    #[test]
    fn prepare_rename_shares_the_rename_route_with_its_own_capability() {
        let rename_only = ServerCapabilities {
            rename_provider: Some(lsp_types::RenameProvider::Bool(true)),
            ..Default::default()
        };
        let with_prepare = ServerCapabilities {
            rename_provider: Some(lsp_types::RenameProvider::RenameOptions(
                lsp_types::RenameOptions {
                    prepare_provider: Some(true),
                    ..Default::default()
                },
            )),
            ..Default::default()
        };
        let server = ServerId::from_static("rust");
        let snap = snapshot(&["rust"], &[], &[("rust", rename_only)]);
        assert_eq!(
            snap.document_support(&LanguageId::from_static("rust"), ToolKind::Rename),
            RouteSupport::Supported {
                server: server.clone()
            }
        );
        assert_eq!(
            snap.document_supports(
                &LanguageId::from_static("rust"),
                ToolKind::Rename,
                Some(Capability::PrepareRename)
            ),
            [RouteSupport::CapabilityNotAdvertised {
                server: server.clone(),
                capability: Capability::PrepareRename,
            }]
        );
        let snap = snapshot(&["rust"], &[], &[("rust", with_prepare)]);
        assert_eq!(
            snap.document_supports(
                &LanguageId::from_static("rust"),
                ToolKind::Rename,
                Some(Capability::PrepareRename)
            ),
            [RouteSupport::Supported { server }]
        );
    }

    #[test]
    fn capability_set_fits_every_capability() {
        assert!(Capability::ALL.len() > 16);
        let caps = ServerCapabilities {
            document_range_formatting_provider: Some(
                lsp_types::DocumentRangeFormattingProvider::Bool(true),
            ),
            ..Default::default()
        };
        assert!(CapabilitySet::of(&caps).contains(Capability::FormatRange));
    }

    #[test]
    fn registered_server_with_capability_is_supported() {
        let snap = snapshot(&["rust"], &[], &[("rust", rust_caps(true))]);
        assert_eq!(
            snap.document_support(&LanguageId::from_static("rust"), ToolKind::Hover),
            RouteSupport::Supported {
                server: ServerId::from_static("rust")
            }
        );
    }

    #[test]
    fn registered_server_without_capability_is_not_advertised() {
        let snap = snapshot(&["rust"], &[], &[("rust", rust_caps(false))]);
        assert_eq!(
            snap.document_support(&LanguageId::from_static("rust"), ToolKind::Hover),
            RouteSupport::CapabilityNotAdvertised {
                server: ServerId::from_static("rust"),
                capability: Capability::Hover,
            }
        );
        assert_eq!(
            snap.document_support(&LanguageId::from_static("rust"), ToolKind::Diagnostics),
            RouteSupport::Supported {
                server: ServerId::from_static("rust")
            }
        );
    }

    fn snapshot_with_pull(pull: PullSupport) -> ToolSupportSnapshot {
        ToolSupportSnapshot {
            language_map: rust_language_map(),
            running: HashMap::from([(
                ServerId::from_static("rust"),
                RunningSupport {
                    caps: CapabilitySet::of(&rust_caps(true)),
                    pull,
                },
            )]),
            ..snapshot(&["rust"], &[], &[("rust", rust_caps(true))])
        }
    }

    /// #666: a server that advertises no pull provider, and has not shown it
    /// answers pulls, is reported as answering `get_diagnostics` from the push
    /// cache; one that advertises or answers is plain supported.
    #[test]
    fn diagnostics_route_is_push_only_unless_pull_is_advertised_or_answered() {
        let language = LanguageId::from_static("rust");
        let server = ServerId::from_static("rust");
        for (pull, push_only) in [
            (PullSupport::Advertised, false),
            (PullSupport::Answers, false),
            (PullSupport::Probing, true),
            (PullSupport::Unsupported, true),
        ] {
            let support =
                snapshot_with_pull(pull).document_support(&language, ToolKind::Diagnostics);
            let expected = if push_only {
                RouteSupport::PushOnly {
                    server: server.clone(),
                }
            } else {
                RouteSupport::Supported {
                    server: server.clone(),
                }
            };
            assert_eq!(support, expected, "{pull:?}");
        }
        assert_eq!(
            snapshot_with_pull(PullSupport::Unsupported)
                .document_support(&language, ToolKind::Hover),
            RouteSupport::Supported { server },
            "only the diagnostics route is affected"
        );
    }

    #[test]
    fn client_without_server_capabilities_is_initializing() {
        let snap = snapshot(&["rust"], &[], &[]);
        assert_eq!(
            snap.document_support(&LanguageId::from_static("rust"), ToolKind::Hover),
            RouteSupport::Initializing
        );
    }

    #[test]
    fn expected_but_unregistered_server_is_initializing() {
        let snap = snapshot(&[], &["rust"], &[]);
        assert_eq!(
            snap.document_support(&LanguageId::from_static("rust"), ToolKind::Hover),
            RouteSupport::Initializing
        );
        assert_eq!(
            snap.workspace_support(ToolKind::WorkspaceSymbols),
            RouteSupport::Initializing
        );
    }

    #[test]
    fn capability_set_holds_exactly_the_advertised_capabilities() {
        let set = CapabilitySet::of(&rust_caps(true));
        for capability in Capability::ALL {
            assert_eq!(
                set.contains(capability),
                capability == Capability::Hover,
                "{capability:?}"
            );
        }
        assert_eq!(
            CapabilitySet::of(&ServerCapabilities::default()),
            CapabilitySet::default()
        );
    }

    /// A server's whole lifecycle, step by step (expected, registered, taken
    /// out for a restart, restored): at no step does a snapshot read it as
    /// `no_server`, because each step is one slot transition.
    #[tokio::test]
    async fn server_is_never_misreported_across_registration_and_restart_steps() {
        use crate::lsp::LspServer;

        let id = ServerId::from_static("rust");
        let translator = Translator::builder()
            .with_router(ToolRouter::catch_all([(
                id.clone(),
                LanguageId::from_static("rust"),
            )]))
            .build();
        let check = |step: &str| {
            let snap = translator.tool_support_snapshot();
            assert_ne!(
                snap.document_support(&LanguageId::from_static("rust"), ToolKind::Hover),
                RouteSupport::NoServer,
                "document route, {step}"
            );
            assert_ne!(
                snap.workspace_support(ToolKind::WorkspaceSymbols),
                RouteSupport::NoServer,
                "workspace route, {step}"
            );
        };

        translator.set_expected_servers(HashSet::from([id.clone()]));
        check("expected");
        translator.register_server(id.clone(), LspServer::new_for_test(rust_caps(true)));
        check("registered");
        let held = lock_std(&translator.servers).take_for_restart(&id);
        check("taken for restart");
        let refused = lock_std(&translator.servers).restore(&id, held.unwrap());
        assert!(refused.is_none());
        check("restored");
        translator.clear_expected_servers();
        check("expectation cleared");
        assert_eq!(
            translator
                .tool_support_snapshot()
                .document_support(&LanguageId::from_static("rust"), ToolKind::Hover),
            RouteSupport::Supported { server: id }
        );
    }

    #[test]
    fn language_without_live_route_is_listed_as_no_server() {
        let mut router = ToolRouter::catch_all([(
            ServerId::from_static("rust"),
            LanguageId::from_static("rust"),
        )]);
        router.rebind_to_registered(&HashSet::new());
        let snap = ToolSupportSnapshot {
            language_map: rust_language_map(),
            router: Arc::new(router),
            configured_router: Arc::new(ToolRouter::default()),
            failures: Vec::new(),
            expected: HashSet::new(),
            dead: HashSet::new(),
            running: HashMap::new(),
            registered: HashSet::new(),
            idle: HashMap::new(),
            file: None,
        };
        assert_eq!(snap.languages(), ["rust"]);
        assert_eq!(
            snap.document_support(&LanguageId::from_static("rust"), ToolKind::Hover),
            RouteSupport::NoServer
        );
    }

    #[test]
    fn test_languages_list_mapped_languages_with_a_route_including_the_react_base() {
        let mut language_map = LanguageMap::from(HashMap::from([
            (
                FileExtension::from_static("ts"),
                LanguageId::from_static("typescript"),
            ),
            (
                FileExtension::from_static("tsx"),
                LanguageId::from_static("typescriptreact"),
            ),
            (
                FileExtension::from_static("py"),
                LanguageId::from_static("python"),
            ),
        ]));
        language_map.insert(
            crate::config::PatternTarget::Name(crate::config::FileName::from_static("Makefile")),
            LanguageId::from_static("make"),
        );
        let snap = ToolSupportSnapshot {
            language_map: Arc::new(language_map),
            router: Arc::new(ToolRouter::catch_all([
                (
                    ServerId::from_static("ts"),
                    LanguageId::from_static("typescript"),
                ),
                (
                    ServerId::from_static("make-lsp"),
                    LanguageId::from_static("make"),
                ),
                (
                    ServerId::from_static("unmapped"),
                    LanguageId::from_static("zig"),
                ),
            ])),
            configured_router: Arc::new(ToolRouter::default()),
            failures: Vec::new(),
            expected: HashSet::new(),
            dead: HashSet::new(),
            running: HashMap::new(),
            registered: HashSet::new(),
            idle: HashMap::new(),
            file: None,
        };
        assert_eq!(snap.languages(), ["make", "typescript", "typescriptreact"]);
    }

    #[test]
    fn nothing_configured_workspace_support_is_no_server() {
        let snap = ToolSupportSnapshot {
            language_map: rust_language_map(),
            router: Arc::new(ToolRouter::default()),
            configured_router: Arc::new(ToolRouter::default()),
            failures: Vec::new(),
            expected: HashSet::new(),
            dead: HashSet::new(),
            running: HashMap::new(),
            registered: HashSet::new(),
            idle: HashMap::new(),
            file: None,
        };
        assert_eq!(snap.languages().len(), 0);
        assert_eq!(
            snap.workspace_support(ToolKind::WorkspaceSymbols),
            RouteSupport::NoServer
        );
    }

    #[tokio::test]
    async fn translator_snapshot_reflects_registered_capabilities() {
        let dir = TempDir::new().unwrap();
        let id = ServerId::from_static("rust");
        let (translator, _fake) = translator_with_capabilities(&dir, &id, rust_caps(true));
        let snap = translator.tool_support_snapshot();
        assert_eq!(
            snap.document_support(&LanguageId::from_static("rust"), ToolKind::Hover),
            RouteSupport::Supported { server: id.clone() }
        );
        assert_eq!(
            snap.document_support(&LanguageId::from_static("rust"), ToolKind::Rename),
            RouteSupport::CapabilityNotAdvertised {
                server: id,
                capability: Capability::Rename,
            }
        );
    }

    #[tokio::test]
    async fn report_file_validates_and_detects_the_language() {
        let dir = TempDir::new().unwrap();
        let (translator, _fake) = translator_with_capabilities(
            &dir,
            &ServerId::from_static("rust"),
            ServerCapabilities::default(),
        );
        let file = dir.path().join("a.rs");
        std::fs::write(&file, "").unwrap();
        let report_file = translator.report_file(&client_path(&file)).await.unwrap();
        assert_eq!(
            translator
                .tool_support_snapshot()
                .restricted_to(Some(report_file))
                .languages(),
            ["rust"]
        );
        assert!(
            translator
                .report_file(&client_path("/definitely/missing.rs"))
                .await
                .is_err()
        );
    }

    fn startup_failure(id: &str, reason: StartupFailure) -> ServerSpawnFailure {
        ServerSpawnFailure {
            server_id: ServerId::new(id).unwrap(),
            language_id: LanguageId::from_static("rust"),
            command: ServerCommand::from_static("rust-analyzer"),
            reason,
        }
    }

    /// A translator routing `rust` to a server that never started for `reason`.
    fn unstarted_translator(dir: &TempDir, reason: StartupFailure) -> Arc<Translator> {
        let translator = Translator::builder()
            .with_extensions(HashMap::from([(
                FileExtension::from_static("rs"),
                LanguageId::from_static("rust"),
            )]))
            .with_router(ToolRouter::catch_all([(
                ServerId::from_static("rust"),
                LanguageId::from_static("rust"),
            )]))
            .with_workspace_roots(
                crate::bridge::WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap(),
            )
            .build();
        translator.record_startup_failures(&[startup_failure("rust", reason)]);
        translator.rebind_router_to_settled();
        translator
    }

    #[test]
    fn test_unstarted_server_is_named_with_the_tool_call_error() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("a.rs");
        let cases = [
            (
                StartupFailure::InitTaskPanicked,
                NotStartedReason::FailedToStart,
            ),
            (
                StartupFailure::RefusedUntrustedWorkspace(UntrustedRefusal::NotAllowed {
                    builtin: None,
                }),
                NotStartedReason::Refused,
            ),
        ];
        for (failure, expected_reason) in cases {
            let translator = unstarted_translator(&dir, failure);
            let call_error = translator
                .client_for_file(&file, ToolKind::Hover)
                .unwrap_err();

            let support = translator
                .tool_support_snapshot()
                .document_support(&LanguageId::from_static("rust"), ToolKind::Hover);

            assert_eq!(
                support,
                RouteSupport::NotStarted {
                    server: ServerId::from_static("rust"),
                    reason: expected_reason,
                    message: ErrorChain(&call_error).to_string(),
                }
            );
        }
    }

    #[test]
    fn test_unstarted_workspace_claimant_reports_every_failure() {
        let dir = TempDir::new().unwrap();
        let translator = unstarted_translator(&dir, StartupFailure::InitTaskPanicked);

        let support = translator
            .tool_support_snapshot()
            .workspace_support(ToolKind::WorkspaceSymbols);

        assert_matches!(
            support,
            RouteSupport::NotStarted { server, message, .. }
                if server == "rust" && message.starts_with("all LSP servers failed to initialize")
        );
    }

    fn workspace_symbol_caps(advertised: bool) -> ServerCapabilities {
        ServerCapabilities {
            workspace_symbol_provider: advertised
                .then_some(lsp_types::WorkspaceSymbolProvider::Bool(true)),
            ..Default::default()
        }
    }

    fn polyglot_snapshot(
        registered: &[(&str, bool)],
        expected: &[&str],
        refused: &[&str],
    ) -> ToolSupportSnapshot {
        let ids = |names: &[&str]| -> HashSet<ServerId> {
            names.iter().map(|n| ServerId::new(*n).unwrap()).collect()
        };
        let configured = ToolRouter::catch_all([
            (ServerId::from_static("a"), LanguageId::from_static("rust")),
            (
                ServerId::from_static("b"),
                LanguageId::from_static("python"),
            ),
        ]);
        let refused = ids(refused);
        let mut live = configured.clone();
        live.rebind(|id| {
            if refused.contains(id) {
                ServerSettlement::Failed
            } else {
                ServerSettlement::Registered
            }
        });
        let mut failures: Vec<ServerSpawnFailure> = refused
            .iter()
            .map(|id| {
                startup_failure(
                    id.as_str(),
                    StartupFailure::RefusedUntrustedWorkspace(UntrustedRefusal::NotAllowed {
                        builtin: None,
                    }),
                )
            })
            .collect();
        failures.sort_by(|a, b| a.server_id.as_str().cmp(b.server_id.as_str()));
        ToolSupportSnapshot {
            language_map: rust_language_map(),
            configured_router: Arc::new(configured),
            router: Arc::new(live),
            failures,
            expected: ids(expected),
            dead: HashSet::new(),
            running: registered
                .iter()
                .map(|(id, advertised)| {
                    (
                        ServerId::new(*id).unwrap(),
                        RunningSupport {
                            caps: CapabilitySet::of(&workspace_symbol_caps(*advertised)),
                            pull: PullSupport::Advertised,
                        },
                    )
                })
                .collect(),
            registered: ids(&registered.iter().map(|(id, _)| *id).collect::<Vec<_>>()),
            idle: HashMap::new(),
            file: None,
        }
    }

    #[test]
    fn workspace_fan_out_support_names_the_first_capable_server_in_config_order() {
        let snap = polyglot_snapshot(&[("a", false), ("b", true)], &[], &[]);
        assert_eq!(
            snap.workspace_support(ToolKind::WorkspaceSymbols),
            RouteSupport::Supported {
                server: ServerId::from_static("b")
            }
        );
        let both = polyglot_snapshot(&[("a", true), ("b", true)], &[], &[]);
        assert_eq!(
            both.workspace_support(ToolKind::WorkspaceSymbols),
            RouteSupport::Supported {
                server: ServerId::from_static("a")
            }
        );
    }

    #[test]
    fn workspace_fan_out_support_reports_initializing_before_a_capability_gap() {
        let snap = polyglot_snapshot(&[("a", false)], &["b"], &[]);
        assert_eq!(
            snap.workspace_support(ToolKind::WorkspaceSymbols),
            RouteSupport::Initializing
        );
    }

    #[test]
    fn workspace_fan_out_support_reports_the_first_gap_when_nothing_is_capable() {
        let snap = polyglot_snapshot(&[("a", false), ("b", false)], &[], &[]);
        assert_eq!(
            snap.workspace_support(ToolKind::WorkspaceSymbols),
            RouteSupport::CapabilityNotAdvertised {
                server: ServerId::from_static("a"),
                capability: Capability::WorkspaceSymbols,
            }
        );
    }

    #[test]
    fn workspace_fan_out_support_without_registered_or_expected_servers_is_no_server() {
        let snap = polyglot_snapshot(&[], &[], &[]);
        assert_eq!(
            snap.workspace_support(ToolKind::WorkspaceSymbols),
            RouteSupport::NoServer
        );
    }

    /// With one server refused by untrusted-workspace mode the eligible set
    /// is a single server and the single-server route applies.
    #[test]
    fn workspace_support_ignores_a_refused_server() {
        let snap = polyglot_snapshot(&[("a", false), ("b", true)], &[], &["a"]);
        assert_eq!(
            snap.workspace_support(ToolKind::WorkspaceSymbols),
            RouteSupport::Supported {
                server: ServerId::from_static("b")
            }
        );
    }

    fn member(server: &'static str, status: MemberStatus) -> MemberSupport {
        MemberSupport::new(ServerId::from_static(server), status)
    }

    #[test]
    fn workspace_members_name_each_server_in_config_order() {
        let snap = polyglot_snapshot(&[("a", true)], &["b"], &[]);
        assert_eq!(
            snap.workspace_members(ToolKind::WorkspaceSymbols),
            [
                member("a", MemberStatus::Supported),
                member("b", MemberStatus::Initializing),
            ]
        );
    }

    #[test]
    fn workspace_members_report_an_absent_or_dead_member_as_unavailable() {
        let absent = polyglot_snapshot(&[("a", true)], &[], &[]);
        assert_eq!(
            absent.workspace_members(ToolKind::WorkspaceSymbols),
            [
                member("a", MemberStatus::Supported),
                member("b", MemberStatus::Unavailable),
            ]
        );
        let mut dead = polyglot_snapshot(&[("a", true), ("b", true)], &[], &[]);
        dead.dead.insert(ServerId::from_static("a"));
        assert_eq!(
            dead.workspace_members(ToolKind::WorkspaceSymbols),
            [
                member("a", MemberStatus::Unavailable),
                member("b", MemberStatus::Supported),
            ]
        );
        assert_eq!(
            dead.workspace_support(ToolKind::WorkspaceSymbols),
            RouteSupport::Supported {
                server: ServerId::from_static("b")
            }
        );
    }

    #[test]
    fn workspace_members_are_empty_without_a_fan_out() {
        let single = polyglot_snapshot(&[("a", true), ("b", true)], &[], &["b"]);
        assert_eq!(
            single.workspace_members(ToolKind::WorkspaceSymbols),
            Vec::<MemberSupport>::new()
        );
    }

    #[test]
    fn the_fan_out_aggregate_stays_anonymous_and_counts_unavailable_as_no_server() {
        let initializing = polyglot_snapshot(&[("a", false)], &["b"], &[]);
        assert_eq!(
            initializing.workspace_support(ToolKind::WorkspaceSymbols),
            RouteSupport::Initializing
        );
        let nothing = polyglot_snapshot(&[], &[], &[]);
        assert_eq!(
            nothing.workspace_support(ToolKind::WorkspaceSymbols),
            RouteSupport::NoServer
        );
    }
}
