//! One-shot setup check behind `mcpls doctor`.
//!
//! Plans the servers exactly as [`serve_with`](crate::serve_with) does, starts
//! the admitted ones, records what each supports and shuts them all down.
//! Refused servers never become a `ServerInitConfig`, so nothing here can start
//! one.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt as _;
use serde::{Serialize, Serializer};
use tokio_util::sync::CancellationToken;

use crate::bridge::{
    Capability, MemberStatus, NotificationReceivers, RouteSupport, ToolSupportSnapshot,
};
use crate::config::{LanguageId, LspServerConfig, ServerId, ToolKind};
use crate::error::{BackgroundTask, Error, ServerSpawnFailure};
use crate::lsp::command_path::resolve_command;
use crate::lsp::{LspServer, ServerInitConfig, ServerStartOutcome, SpawnedServer, process_env};
use crate::redaction::Redactions;
use crate::runtime::{EntryIndex, entries};
use crate::util::{MAX_ERROR_MESSAGE_CALLER_BYTES, on_blocking_pool, truncate_string};
use crate::{ServerConfig, assemble, runtime};

/// Whether the checked setup works.
///
/// Closed: a setup either works or does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Every admitted server initialized, or none was admitted.
    Healthy,
    /// At least one admitted server failed to initialize.
    Unhealthy,
}

/// The result of [`doctor`]: one entry per configured server, in
/// configuration order.
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct DoctorReport {
    /// Whether any admitted server failed.
    pub verdict: Verdict,
    /// What happened to each configured server.
    pub servers: Vec<ServerReport>,
}

/// One configured server in a [`DoctorReport`].
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct ServerReport {
    /// Routing identity of the server.
    pub id: ServerId,
    /// Language the entry is configured for.
    pub language: LanguageId,
    /// Whether it was started, and what came of it.
    #[serde(flatten)]
    pub applicability: Applicability,
}

/// What startup planning decided for a server.
///
/// Only an admitted server has an executable and an initialize outcome.
/// Closed: planning admits, refuses or skips a server.
#[derive(Debug, Serialize)]
#[serde(tag = "applicability", rename_all = "snake_case")]
pub enum Applicability {
    /// No project marker of the server was found in the workspace.
    NotApplicable,
    /// Untrusted-workspace mode did not start it.
    Refused {
        /// Why, and how to allow it.
        reason: String,
    },
    /// The server was started.
    Admitted {
        /// The executable the spawn runs, or `null` when none was found.
        #[serde(serialize_with = "serialize_path")]
        executable: Option<PathBuf>,
        /// How `initialize` ended.
        initialize: InitializeOutcome,
    },
}

/// How starting an admitted server ended.
#[derive(Debug, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
#[non_exhaustive]
pub enum InitializeOutcome {
    /// The server answered `initialize`.
    Succeeded {
        /// The tools it serves.
        coverage: Coverage,
    },
    /// It could not be spawned or did not complete `initialize`.
    Failed {
        /// The redacted, length-bounded failure.
        error: String,
    },
}

/// The tools routed to one running server, as `get_tool_support` computes them.
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct Coverage {
    /// Per-document tools, for each language with at least one routed here.
    pub languages: Vec<LanguageCoverage>,
    /// Workspace symbol search, when this server is asked for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_symbols: Option<CoverageStatus>,
}

/// The per-document tools routed to one server for one language.
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct LanguageCoverage {
    /// The language of the files.
    pub language: LanguageId,
    /// Each tool routed to the server for `language`.
    pub tools: Vec<ToolStatus>,
}

/// One routed tool and whether the server can serve it.
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct ToolStatus {
    /// The routed tool.
    pub tool: ToolKind,
    /// What a call would meet.
    #[serde(flatten)]
    pub status: CoverageStatus,
}

/// What a call routed to a running server would meet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[non_exhaustive]
pub enum CoverageStatus {
    /// The server advertises the capability.
    Supported,
    /// Diagnostics are answered from the push cache.
    PushOnly,
    /// The server does not advertise the capability.
    CapabilityNotAdvertised {
        /// The missing capability.
        capability: Capability,
    },
}

/// Checks the configured language servers without serving MCP.
///
/// Plans them as a normal run does (including
/// [`ServerConfig::workspace_trust`]), starts the admitted ones with the
/// configured concurrency, waits until each has initialized or failed, and
/// shuts every started server down before returning. The wait is bounded only
/// by each server's `timeout_seconds`.
///
/// # Errors
///
/// The same configuration errors [`serve_with`](crate::serve_with) reports at
/// startup. A server that fails to start is not an error: it makes the report
/// [`Verdict::Unhealthy`].
///
/// # Examples
///
/// ```
/// use mcpls_core::{ServerConfig, Verdict, doctor};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// # tokio::runtime::Runtime::new()?.block_on(async {
/// let mut config = ServerConfig::default();
/// config.lsp_servers.clear();
///
/// let report = doctor(config).await?;
/// assert_eq!(report.verdict, Verdict::Healthy);
/// # Ok::<(), mcpls_core::Error>(())
/// # })?;
/// # Ok(())
/// # }
/// ```
pub async fn doctor(config: ServerConfig) -> Result<DoctorReport, Error> {
    let assembly = assemble(&config).await?;
    let translator = assembly.translator.build();
    let executables = resolve_executables(&assembly.admitted).await?;

    let mut starts =
        futures::stream::iter(assembly.admitted.iter().map(LspServer::start_contained))
            .buffer_unordered(config.workspace.max_concurrent_server_starts.get());
    let mut failures = Vec::new();
    let mut consumers = Vec::new();
    while let Some(outcome) = starts.next().await {
        match outcome {
            ServerStartOutcome::Started(spawned) => {
                let SpawnedServer { server, lanes } = *spawned;
                let pinned = server.init_config().pinned_tsserver();
                let (id, _) = translator.settle_started(server);
                // Undrained or dropped lanes would warn about lost frames on a healthy run.
                consumers
                    .push(NotificationReceivers::new(lanes, pinned).spawn_discarding(id, None));
            }
            ServerStartOutcome::Failed(failure) => {
                translator.settle_failed(&failure);
                failures.push(failure);
            }
        }
    }

    let report = Findings {
        snapshot: translator.tool_support_snapshot(),
        redactions: translator.server_text_redactions(),
        not_applicable: assembly.not_applicable,
        aliases: assembly.aliases,
        executables,
        failures,
        refusals: assembly.refusals,
    }
    .into_report(&config.lsp_servers);

    runtime::shutdown(&CancellationToken::new(), &translator, None).await;
    for consumer in consumers {
        consumer.abort();
    }
    Ok(report)
}

/// The executable of each admitted server; walks `PATH`, so off the runtime.
async fn resolve_executables(
    admitted: &[ServerInitConfig],
) -> Result<HashMap<ServerId, Option<PathBuf>>, Error> {
    let admitted: Vec<LspServerConfig> = admitted
        .iter()
        .map(|init| init.server_config().clone())
        .collect();
    on_blocking_pool(BackgroundTask::ServerPlanning, move || {
        admitted
            .iter()
            .map(|server| {
                let executable = resolve_command(server, process_env).map(|found| found.spawn);
                (server.id(), executable)
            })
            .collect()
    })
    .await
}

/// Everything learned from planning and starting, before it is laid out per
/// configured server.
struct Findings {
    snapshot: ToolSupportSnapshot,
    redactions: Arc<Redactions>,
    not_applicable: BTreeSet<EntryIndex>,
    aliases: HashMap<ServerId, Vec<ServerId>>,
    executables: HashMap<ServerId, Option<PathBuf>>,
    failures: Vec<ServerSpawnFailure>,
    refusals: Vec<ServerSpawnFailure>,
}

impl Findings {
    fn into_report(self, configured: &[LspServerConfig]) -> DoctorReport {
        let mut servers = Vec::with_capacity(configured.len());
        for (position, server) in entries(configured) {
            let entry = server.id();
            let applicable = !self.not_applicable.contains(&position);
            let ids = self
                .aliases
                .get(&entry)
                .filter(|_| applicable)
                .map_or_else(|| std::slice::from_ref(&entry), Vec::as_slice);
            servers.extend(ids.iter().map(|id| ServerReport {
                id: id.clone(),
                language: server.language_id.clone(),
                applicability: self.applicability(position, id),
            }));
        }
        let verdict = if self.failures.is_empty() {
            Verdict::Healthy
        } else {
            Verdict::Unhealthy
        };
        DoctorReport { verdict, servers }
    }

    /// Ids are unique among applicable entries only, so applicability is
    /// decided per entry before anything is looked up by id.
    fn applicability(&self, position: EntryIndex, id: &ServerId) -> Applicability {
        if self.not_applicable.contains(&position) {
            return Applicability::NotApplicable;
        }
        let of_this = |failure: &&ServerSpawnFailure| &failure.server_id == id;
        if let Some(refusal) = self.refusals.iter().find(of_this) {
            return Applicability::Refused {
                reason: self.shown(refusal.failed_to_start().to_string()),
            };
        }
        let Some(executable) = self.executables.get(id) else {
            return Applicability::NotApplicable;
        };
        let initialize = self.failures.iter().find(of_this).map_or_else(
            || InitializeOutcome::Succeeded {
                coverage: coverage(&self.snapshot, id),
            },
            |failure| InitializeOutcome::Failed {
                error: self.shown(failure.reason.to_string()),
            },
        );
        Applicability::Admitted {
            executable: executable.clone(),
            initialize,
        }
    }

    /// `text` as the report may show it: secrets hidden and length bounded.
    fn shown(&self, mut text: String) -> String {
        self.redactions.redact_in_place(&mut text);
        truncate_string(text, MAX_ERROR_MESSAGE_CALLER_BYTES)
    }
}

/// The tools `snapshot` routes to the running server `id`.
fn coverage(snapshot: &ToolSupportSnapshot, id: &ServerId) -> Coverage {
    let languages = snapshot
        .languages()
        .into_iter()
        .filter_map(|language| {
            let tools: Vec<ToolStatus> = ToolKind::ALL
                .into_iter()
                .filter(|&tool| tool != ToolKind::WorkspaceSymbols)
                .filter_map(|tool| {
                    let status = snapshot
                        .document_supports(&language, tool, Capability::for_tool(tool))
                        .iter()
                        .find_map(|support| status_on(support, id))?;
                    Some(ToolStatus { tool, status })
                })
                .collect();
            (!tools.is_empty()).then_some(LanguageCoverage { language, tools })
        })
        .collect();
    let members = snapshot.workspace_members(ToolKind::WorkspaceSymbols);
    let workspace_symbols = if members.is_empty() {
        status_on(&snapshot.workspace_support(ToolKind::WorkspaceSymbols), id)
    } else {
        members
            .iter()
            .find(|member| member.server() == id)
            .and_then(|member| match member.status() {
                MemberStatus::Supported => Some(CoverageStatus::Supported),
                MemberStatus::CapabilityNotAdvertised { capability } => {
                    Some(CoverageStatus::CapabilityNotAdvertised {
                        capability: *capability,
                    })
                }
                MemberStatus::Initializing | MemberStatus::Unavailable | MemberStatus::OnDemand => {
                    None
                }
            })
    };
    Coverage {
        languages,
        workspace_symbols,
    }
}

/// The status `support` states for the server `id`, if it routes to it.
fn status_on(support: &RouteSupport, id: &ServerId) -> Option<CoverageStatus> {
    match support {
        RouteSupport::Supported { server } if server == id => Some(CoverageStatus::Supported),
        RouteSupport::PushOnly { server } if server == id => Some(CoverageStatus::PushOnly),
        RouteSupport::CapabilityNotAdvertised { server, capability } if server == id => {
            Some(CoverageStatus::CapabilityNotAdvertised {
                capability: *capability,
            })
        }
        RouteSupport::Supported { .. }
        | RouteSupport::PushOnly { .. }
        | RouteSupport::CapabilityNotAdvertised { .. }
        | RouteSupport::Initializing
        | RouteSupport::NotStarted { .. }
        | RouteSupport::NoServer => None,
    }
}

/// Serializes a path lossily, so a non-UTF-8 one cannot fail the whole report.
#[expect(
    clippy::ref_option,
    reason = "serde `serialize_with` passes `&Option<T>`"
)]
fn serialize_path<S: Serializer>(path: &Option<PathBuf>, serializer: S) -> Result<S::Ok, S::Error> {
    path.as_deref()
        .map(Path::to_string_lossy)
        .serialize(serializer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfiguredRoot;

    #[tokio::test]
    async fn doctor_reports_each_instance_of_a_per_root_entry() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config: ServerConfig = toml::from_str(
            r#"
            [[lsp_servers]]
            language_id = "php"
            command = "mcpls-no-such-server"
            root_uri = "per_root"
            [lsp_servers.heuristics]
            project_markers = ["composer.json"]
            "#,
        )
        .unwrap();
        for name in ["one", "two"] {
            let root = dir.path().join(name);
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("composer.json"), "{}").unwrap();
            let root = ConfiguredRoot::new(root.to_str().unwrap()).unwrap();
            config.workspace.roots.push(root);
        }

        let report = doctor(config).await.unwrap();

        let servers: Vec<(&str, bool)> = report
            .servers
            .iter()
            .map(|server| {
                let failed = matches!(
                    server.applicability,
                    Applicability::Admitted {
                        initialize: InitializeOutcome::Failed { .. },
                        ..
                    }
                );
                (server.id.as_str(), failed)
            })
            .collect();
        assert_eq!(servers, [("php#1", true), ("php#2", true)]);
    }
}
