//! # mcpls-core
//!
//! Core library for MCP (Model Context Protocol) to LSP (Language Server Protocol) translation.
//!
//! This crate provides the fundamental building blocks for bridging AI agents with
//! language servers, enabling semantic code intelligence through MCP tools.
//!
//! ## Architecture
//!
//! The library is organized into several modules:
//!
//! - [`lsp`] - LSP client implementation for communicating with language servers
//! - [`mcp`] - MCP tool definitions and handlers
//! - [`bridge`] - Translation layer between MCP and LSP protocols
//! - [`config`] - Configuration types and loading
//! - [`mod@error`] - Error types for the library
//!
//! ## Example
//!
//! ```rust,ignore
//! use mcpls_core::{serve, serve_with, Transport, ServerConfig};
//!
//! #[tokio::main]
//! async fn main() {
//!     let config = ServerConfig::load().expect("failed to load config");
//!     // Stdio (default):
//!     let result = serve(config).await;
//!     // HTTP (requires `transport-http` feature):
//!     // let http = mcpls_core::HttpConfig::new("127.0.0.1:3000".parse().unwrap());
//!     // let result = serve_with(config, Transport::Http(http)).await;
//!
//!     // See `serve`/`serve_with`'s "Shutdown" docs: process::exit avoids a
//!     // runtime-shutdown hang under the stdio transport.
//!     std::process::exit(if result.is_ok() { 0 } else { 1 });
//! }
//! ```

#![cfg_attr(
    not(test),
    warn(clippy::arithmetic_side_effects, clippy::indexing_slicing)
)]
#![cfg_attr(docsrs, feature(doc_cfg))]

pub mod bridge;
pub mod config;
mod doctor;
pub mod error;
mod json_envelope;
pub mod lsp;
pub mod mcp;
mod redaction;
pub(crate) mod runtime;
mod spelling;
pub mod transport;
mod util;

#[cfg(test)]
mod panic_acceptance_tests;
#[cfg(test)]
mod test_lsp;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod util_acceptance_tests;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use bridge::{NotificationCache, Translator, TranslatorBuilder, WorkspaceRoots};
use config::{IdleStopSecs, InstanceScope, ServerId, ToolRouter};
pub use config::{
    ProjectConfigStatus, ProjectConfigTrust, RootConsent, ServerAllowlist, ServerConfig,
    ServerNotAllowed, WorkspaceTrust,
};
pub use doctor::{
    Applicability, Coverage, CoverageStatus, DoctorReport, InitializeOutcome, LanguageCoverage,
    ServerReport, ToolStatus, Verdict, doctor,
};
pub use error::Error;
use error::ServerSpawnFailure;
use lsp::ServerInitConfig;
use lsp::watched_files::FileWatching;
use mcp::SubscriptionRegistry;
use runtime::disk_sweep::{spawn_disk_sweep, stop_disk_sweep};
use runtime::file_watch::{
    PreparedWatch, baseline_setup, prepare_file_watch, spawn_file_watch, stop_file_watch,
};
use runtime::idle_stop::{spawn_idle_stop, stop_idle_stop};
use runtime::pump::{DiagnosticsRoles, PumpShared, PumpWiring};
use runtime::{
    EntryIndex, StartPlan, entries, plan_server_starts, shutdown, spawn_lsp_servers_background,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
pub use transport::Transport;
#[cfg(feature = "transport-http")]
use transport::run_http;
#[cfg(feature = "transport-http")]
#[cfg_attr(docsrs, doc(cfg(feature = "transport-http")))]
pub use transport::{
    AllowedHost, AllowedOrigin, ConnectionLimit, HeaderReadTimeout, HttpConfig, HttpPath,
    InvalidAllowedHost, InvalidAllowedOrigin, InvalidHttpPath, LeaseWindow, ListenLease,
    ProbeDeadline, ProbeInterval, RequestBodyLimit, ResponseStreamDeadline, SessionLimit,
    StreamLiveness, WriteStallTimeout,
};
use transport::{ShutdownSignal, run_stdio};
pub use util::{PanicMessage, escape_control, needs_control_escape};

/// Start the MCPLS server with the given configuration over stdio.
///
/// This is the backward-compatible entry point. It is equivalent to calling
/// `serve_with(config, Transport::Stdio)`.
///
/// # Errors
///
/// Returns an error if:
/// - MCP server setup fails
/// - Configuration is invalid
///
/// # Graceful Degradation
///
/// - **All servers succeed**: Service runs normally
/// - **Partial success**: Logs warnings for failures, continues with available servers
/// - **All servers fail**: Keeps serving; tools for the affected languages return `Error::ServerFailedToStart` with the spawn failure
///
/// # Shutdown
///
/// See [`serve_with`]'s "Shutdown" section — this function uses
/// [`Transport::Stdio`], so the same `std::process::exit` requirement
/// applies to callers.
pub async fn serve(config: ServerConfig) -> Result<(), Error> {
    serve_with(config, Transport::Stdio).await
}

/// Resolves the workspace roots and plans the server starts on the blocking
/// pool, since both walk the file system.
///
/// `initialize` still waits for the plan: it is needed to build the router the
/// MCP server answers from. Only the runtime workers stay free.
async fn plan_off_runtime(
    config: &ServerConfig,
    redactions: &Arc<redaction::Redactions>,
) -> Result<(WorkspaceRoots, StartPlan), Error> {
    let (config, redactions) = (config.clone(), Arc::clone(redactions));
    util::on_blocking_pool(error::BackgroundTask::ServerPlanning, move || {
        let roots = WorkspaceRoots::from_configured(&config.workspace.roots)?;
        let plan = plan_server_starts(&config, &roots, &redactions);
        Ok((roots, plan))
    })
    .await?
}

/// A validated and planned run, before any server is started.
struct Assembly {
    /// Router, expected servers and refusals are set; nothing is running.
    translator: TranslatorBuilder,
    admitted: Vec<ServerInitConfig>,
    refusals: Vec<ServerSpawnFailure>,
    /// Positions in `ServerConfig::lsp_servers` that planning skipped.
    not_applicable: BTreeSet<EntryIndex>,
    /// The server ids of each entry that runs under other ids than its own.
    aliases: HashMap<ServerId, Vec<ServerId>>,
    /// The diagnostics roles the pumps of `admitted` start with.
    roles: DiagnosticsRoles,
    workspace_roots: WorkspaceRoots,
}

/// The diagnostics roles, knowing which part of the workspace each instance of
/// a `per_root` entry publishes for.
fn diagnostics_roles(servers: &[ServerInitConfig]) -> DiagnosticsRoles {
    DiagnosticsRoles::scoped(
        servers
            .iter()
            .filter_map(|init| Some((init.server_config().id(), init.instance()?.clone())))
            .collect(),
    )
}

/// Validates `config`, plans its servers and builds the translator over them:
/// the part of startup [`serve_with`] and [`doctor()`] share.
async fn assemble(config: &ServerConfig) -> Result<Assembly, Error> {
    // A programmatic `ServerConfig` skips the allowlist check the `load_*` functions run.
    config.validate()?;

    let language_map = config.build_effective_language_map();

    let startup_redactions = Arc::new(redaction::Redactions::for_servers(
        &config.lsp_servers,
        lsp::current_environment(),
    ));
    let (workspace_roots, mut plan) = plan_off_runtime(config, &startup_redactions).await?;
    let not_applicable = std::mem::take(&mut plan.not_applicable);
    // The router below sees instance ids, which hide an id that a split
    // `per_root` entry shares with another entry.
    config::check_unique_ids(
        entries(&config.lsp_servers)
            .filter(|(position, _)| !not_applicable.contains(position))
            .map(|(_, server)| server),
    )?;
    let aliases = std::mem::take(&mut plan.aliases);
    let (admitted, refused, refusals) = plan.into_parts();
    let split = admitted
        .iter()
        .filter(|init| init.instance().is_some_and(InstanceScope::is_split))
        .map(|init| init.server_config().id())
        .collect();

    // Built over the applicable (post-heuristics) configs only: this is where
    // #174's workspace-scoped routing rules (duplicate ServerId, conflicting
    // `handles` claims) are enforced -- a startup error naming the
    // conflicting `[[lsp_servers]]` entries, not a silent drop.
    let router = ToolRouter::from_instances(
        admitted
            .iter()
            .map(|init| (init.server_config(), init.instance()))
            .chain(
                refused
                    .iter()
                    .map(|refused| (&refused.config, refused.scope.as_ref())),
            ),
        workspace_roots.canonical(),
    )?;

    // Mark applicable servers as "expected" so a tool call that arrives while
    // its server is still initializing gets a clear "still initializing" error
    // (instead of "no server configured"), telling the caller to wait and retry.
    let expected_servers: HashSet<ServerId> =
        admitted.iter().map(|c| c.server_config().id()).collect();
    let translator = Translator::builder()
        .with_startup_redactions(startup_redactions)
        .with_resource_limits(config.workspace.resource_limits())
        .with_workspace_trust(config.workspace_trust.clone())
        .with_extensions(language_map)
        .with_file_patterns(
            config
                .lsp_servers
                .iter()
                .flat_map(|server| server.file_patterns.iter().cloned()),
        )
        .with_router(router)
        .with_entry_servers(split, aliases.clone())
        .with_max_concurrent_server_starts(config.workspace.max_concurrent_server_starts)
        .with_indexing_ready_timeout(config.workspace.indexing_ready_timeout_seconds)
        .with_workspace_roots(workspace_roots.clone())
        .with_expected_servers(expected_servers)
        .with_refusals(&refusals);

    Ok(Assembly {
        translator,
        roles: diagnostics_roles(&admitted),
        admitted,
        refusals,
        not_applicable,
        aliases,
        workspace_roots,
    })
}

/// Start the MCPLS server with an explicit transport.
///
/// Performs all shared setup (workspace discovery, LSP spawning, translator
/// initialization, diagnostic pump tasks) and then delegates to the
/// appropriate transport runner.
///
/// # Errors
///
/// Returns an error if:
/// - The MCP server or transport fails to start
/// - Configuration is invalid, including two applicable `[[lsp_servers]]`
///   entries whose per-tool routing is ambiguous in this workspace (shared
///   routing identity, two catch-alls, or the same tool claimed by both) --
///   see `config::ToolRouter::from_configs`
///
/// # DNS rebinding protection (HTTP transport)
///
/// When using `Transport::Http`, the underlying rmcp service validates the
/// inbound `Host` header against an allowlist that defaults to loopback
/// addresses only (`localhost`, `127.0.0.1`, `::1`). Requests with any other
/// `Host` value are rejected with `421 Misdirected Request`.
///
/// If you bind to a non-loopback address (e.g. `0.0.0.0:3000`) and expose the
/// service through a reverse proxy, the proxy must forward `Host: localhost`
/// (or another loopback alias) to the mcpls process. Direct non-loopback
/// access is intentionally blocked to prevent DNS-rebinding attacks.
///
/// # Shutdown
///
/// [`Transport::Stdio`] is backed by `tokio::io::stdin()`, which internally
/// parks an uncancellable blocking-pool thread in a raw `read()` syscall
/// that only returns on more input or EOF. If your `main` uses
/// `#[tokio::main]` and simply returns after awaiting this function, the
/// macro-generated runtime-shutdown wrapper blocks waiting for that thread
/// -- hanging indefinitely on `SIGTERM`/`SIGINT` as long as the MCP
/// client's stdin write end is still open, since that never triggers EOF.
/// Call `std::process::exit` right after this function resolves instead of
/// returning normally from `main`, as in the example below (see mcpls's own
/// `mcpls-cli` binary; tracked as #308). This does not apply to
/// `Transport::Http`, which never touches `tokio::io::stdin()`.
///
/// # Examples
///
/// ```rust,ignore
/// use mcpls_core::{serve_with, Transport, ServerConfig};
///
/// #[tokio::main]
/// async fn main() {
///     let config = ServerConfig::load().expect("failed to load config");
///     let exit_code = match serve_with(config, Transport::Stdio).await {
///         Ok(()) => 0,
///         Err(_) => 1,
///     };
///     // See "Shutdown" above: process::exit avoids a runtime-shutdown hang.
///     std::process::exit(exit_code);
/// }
/// ```
pub async fn serve_with(config: ServerConfig, transport: Transport) -> Result<(), Error> {
    info!("Starting MCPLS server...");

    // Registered before any other startup work -- including
    // `spawn_lsp_servers_background` below, which spawns LSP child processes
    // concurrently on another worker thread -- so a `SIGTERM`/`SIGINT`
    // arriving during config validation, workspace-root heuristics, or LSP
    // spawning is caught rather than hitting the OS's default disposition
    // (immediate termination, skipping the `shutdown()` cleanup below
    // entirely; any LSP child mid-spawn still dies with the lifeline/job
    // binding, see #270 and #526). See
    // `ShutdownSignal`'s docs for why this must be a single instance carried
    // through by value rather than re-registered later.
    let shutdown_signal = ShutdownSignal::new();

    let Assembly {
        translator,
        admitted: applicable_configs,
        refusals,
        workspace_roots,
        not_applicable: _,
        aliases: _,
        roles,
    } = assemble(&config).await?;

    info!(
        count = applicable_configs.len(),
        "Attempting to spawn applicable LSP server(s)..."
    );

    // Built here (rather than alongside `subscription_registry` below) so
    // it can be handed to the translator, which uses it to invalidate a
    // respawned server's stale cached diagnostics -- see
    // `TranslatorBuilder::with_notification_cache`. Independent of `translator`
    // itself, which holds no outer lock: the pump only ever locks this
    // cache, so it never contends with a request handler running an
    // in-flight LSP round-trip.
    let notification_cache = Arc::new(Mutex::new(NotificationCache::new()));

    // moved, not cloned -- `config`'s last use is above
    let (project_config_status, mcp) = (config.project_config_status, config.mcp);
    let max_concurrent_server_starts = config.workspace.max_concurrent_server_starts;

    // Shared state, built BEFORE LSP initialization so the MCP server can answer
    // `initialize` immediately. LSP servers (which can take minutes to initialize
    // on a large solution, e.g. a 130-project Unity .sln via OmniSharp) are spawned
    // in a background task and registered into this shared translator once ready.
    // Blocking the MCP handshake on LSP init makes slow servers exceed the client's
    // initialize-request timeout (Claude Code: ~60s) -> "Request timed out".
    // `workspace_roots` is fixed for the server's lifetime and cheap to clone,
    // so cache-only handlers (e.g. `get_cached_diagnostics`, `read_resource`)
    // validate a path from their own copy without locking `translator` below.

    // Shared across every session (one per HTTP session, or the sole stdio
    // session): each joins it on its first subscribe -- see
    // `SubscriptionRegistry`.
    let subscription_registry = SubscriptionRegistry::new();

    // Cancels the pump and startup tasks; dropping `serve_with` cancels it too.
    let cancel = CancellationToken::new();
    let _cancel_on_drop = cancel.clone().drop_guard();

    let pump_shared = PumpShared {
        roles,
        notification_cache: Arc::clone(&notification_cache),
        subs: subscription_registry.clone(),
        workspace_roots: workspace_roots.clone(),
    };
    let shortest_idle_bound = shortest_idle_bound(&applicable_configs);
    let prepared_watch = file_watching_wanted(&applicable_configs).then(prepare_file_watch);
    let translator = share_translator(
        translator,
        &notification_cache,
        PumpWiring::new(pump_shared.clone(), cancel.clone()),
        prepared_watch.as_ref(),
    );
    let applicable_configs = watching_configs(applicable_configs, prepared_watch.as_ref());

    let lsp_init_handle = if applicable_configs.is_empty() {
        warn_protocol_only(if refusals.is_empty() {
            ProtocolOnlyCause::NothingConfigured
        } else {
            ProtocolOnlyCause::AllRefused
        });
        None
    } else {
        info!(
            count = applicable_configs.len(),
            "Spawning LSP server(s) in the background..."
        );
        Some(spawn_lsp_servers_background(
            applicable_configs,
            Arc::clone(&translator),
            pump_shared,
            cancel.clone(),
            max_concurrent_server_starts,
        ))
    };
    let disk_sweep = spawn_disk_sweep(
        &translator,
        &notification_cache,
        &subscription_registry,
        &cancel,
    );

    let file_watch = prepared_watch.map(|watch| spawn_file_watch(&translator, watch, &cancel));
    let idle_stop = spawn_idle_stop(
        &translator,
        &subscription_registry,
        shortest_idle_bound,
        &cancel,
    );

    info!("Starting MCP server with rmcp...");
    let mcp_server = mcp::McplsServer::new(
        Arc::clone(&translator),
        Arc::clone(&notification_cache),
        workspace_roots,
        subscription_registry,
        project_config_status,
        mcp,
    );
    info!("MCPLS server initialized successfully");

    let result = match transport {
        Transport::Stdio => {
            info!("Listening for MCP requests on stdio...");
            run_stdio(mcp_server, shutdown_signal).await
        }
        #[cfg(feature = "transport-http")]
        Transport::Http(cfg) => run_http(mcp_server, cfg, shutdown_signal).await,
    };

    if let Some(idle_stop) = idle_stop {
        stop_idle_stop(idle_stop).await;
    }
    if let Some(file_watch) = file_watch {
        stop_file_watch(file_watch).await;
    }
    stop_disk_sweep(disk_sweep).await;
    shutdown(&cancel, &translator, lsp_init_handle).await;

    info!("MCPLS server shutting down");
    result
}

/// The shortest `idle_stop_seconds` among `configs`, when any has one.
fn shortest_idle_bound(configs: &[ServerInitConfig]) -> Option<std::time::Duration> {
    configs
        .iter()
        .filter_map(|config| config.server_config().idle_stop_seconds)
        .map(IdleStopSecs::as_duration)
        .min()
}

/// Completes the single-owner setup of `builder` and shares the translator.
fn share_translator(
    builder: TranslatorBuilder,
    notification_cache: &Arc<Mutex<NotificationCache>>,
    wiring: PumpWiring,
    watch: Option<&PreparedWatch>,
) -> Arc<Translator> {
    let builder = builder
        .with_notification_cache(Arc::clone(notification_cache))
        .with_notification_wiring(Arc::new(wiring));
    match watch {
        Some(watch) => builder.with_file_watching(watch.wiring()),
        None => builder,
    }
    .build()
}

/// Whether some server can be offered file watching.
fn file_watching_wanted(configs: &[ServerInitConfig]) -> bool {
    configs
        .iter()
        .any(|config| config.file_watching() == FileWatching::Enabled)
}

/// Wires every config to the watch signal of `watch`, when file watching is on.
fn watching_configs(
    configs: Vec<ServerInitConfig>,
    watch: Option<&PreparedWatch>,
) -> Vec<ServerInitConfig> {
    let Some(watch) = watch else {
        return configs;
    };
    configs
        .into_iter()
        .map(|config| {
            config
                .with_watch_signal(watch.signal().clone())
                .with_baseline(baseline_setup())
        })
        .collect()
}

/// Why no LSP server is started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProtocolOnlyCause {
    /// The configuration has no server applicable to the workspace.
    NothingConfigured,
    /// An untrusted workspace refused every applicable server.
    AllRefused,
}

/// Logs why no LSP server is started.
fn warn_protocol_only(cause: ProtocolOnlyCause) {
    match cause {
        ProtocolOnlyCause::NothingConfigured => {
            warn!("No applicable LSP servers configured — starting in protocol-only mode");
        }
        ProtocolOnlyCause::AllRefused => warn!(
            "The workspace is untrusted and no applicable LSP server was allowed — starting \
             in protocol-only mode; allow servers with `--allow-server <id>`"
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use super::*;
    use crate::config::{
        IndexingReadyTimeoutSecs, LanguageId, PositionEncodings, ServerStartConcurrency,
        TimeoutSecs,
    };

    /// #1144: the startup wiring of a `per_root` entry, which every piece
    /// below it is handed: the split servers and aliases, the start limit of
    /// searches and the part of the workspace each pump publishes for.
    #[tokio::test]
    async fn assemble_wires_the_instances_of_a_per_root_entry() {
        let dir = tempfile::TempDir::new().unwrap();
        let roots = ["one", "two"].map(|name| {
            let root = dir.path().join(name);
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("composer.json"), "{}").unwrap();
            root
        });
        let mut config: ServerConfig = toml::from_str(
            r#"
            [workspace]
            max_concurrent_server_starts = 1
            [[lsp_servers]]
            language_id = "php"
            command = "phpactor"
            [lsp_servers.heuristics]
            project_markers = ["composer.json"]
            "#,
        )
        .unwrap();
        config.workspace.roots = roots
            .iter()
            .map(|root| crate::config::ConfiguredRoot::new(root.to_str().unwrap()).unwrap())
            .collect();

        let assembly = assemble(&config).await.unwrap();

        let instances = ["php#1", "php#2"].map(ServerId::from_static);
        let scoped = instances
            .iter()
            .all(|id| assembly.roles.scope_of(id).is_some());
        assert!(scoped);
        let translator = assembly.translator.build();
        let (split, aliases, permits) = translator.search_wiring();
        assert_eq!(*split, HashSet::from(instances.clone()));
        assert_eq!(aliases[&ServerId::from_static("php")], instances);
        assert_eq!(permits, 1);
    }

    /// Splitting a `per_root` entry renames its instances, which must not hide
    /// that another applicable entry has the same configured id.
    #[tokio::test]
    async fn assemble_refuses_an_id_shared_with_a_split_per_root_entry() {
        let dir = tempfile::TempDir::new().unwrap();
        let roots = ["one", "two"].map(|name| {
            let root = dir.path().join(name);
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("composer.json"), "{}").unwrap();
            root
        });
        let mut config: ServerConfig = toml::from_str(
            r#"
            [[lsp_servers]]
            language_id = "php"
            command = "phpactor"
            [lsp_servers.heuristics]
            project_markers = ["composer.json"]
            [[lsp_servers]]
            language_id = "php"
            command = "intelephense"
            handles = ["hover"]
            "#,
        )
        .unwrap();
        config.workspace.roots = roots
            .iter()
            .map(|root| crate::config::ConfiguredRoot::new(root.to_str().unwrap()).unwrap())
            .collect();

        let error = assemble(&config).await.err();

        assert_matches!(
            error,
            Some(Error::Config(crate::error::ConfigError::DuplicateServerId { id, .. }))
                if id == ServerId::from_static("php")
        );
    }

    // Tests for graceful degradation behavior
    mod graceful_degradation_tests {
        use super::*;
        use crate::config::{DocumentLimit, FilePattern, SearchDepth, ServerCommand, SizeLimit};

        #[tokio::test]
        async fn test_serve_degrades_when_all_servers_fail_to_spawn() {
            use crate::config::{LspServerConfig, ServerStartConcurrency, WorkspaceConfig};

            // A configured server whose command cannot spawn used to make serve()
            // fail synchronously with AllServersFailedToInit.
            // LSP initialization now runs in a background task so the MCP
            // `initialize` handshake is never blocked, which means the spawn
            // failure is handled in the background instead: serve() starts the MCP
            // server in degraded mode (mirroring `test_serve_starts_with_empty_config`)
            // rather than failing fast. Any error it surfaces must therefore be a
            // transport/MCP error from the closed test connection, NOT a fail-fast
            // server-availability error.
            let config = ServerConfig {
                mcp: crate::config::McpConfig::default(),
                workspace: WorkspaceConfig {
                    roots: vec![crate::config::ConfiguredRoot::new("/tmp/test-workspace").unwrap()],
                    position_encodings: PositionEncodings::DEFAULT,
                    language_extensions: vec![],
                    heuristics_max_depth: SearchDepth::DEFAULT,
                    max_documents: DocumentLimit::DEFAULT,
                    max_file_size: SizeLimit::DEFAULT,
                    indexing_ready_timeout_seconds: IndexingReadyTimeoutSecs::DEFAULT,
                    max_concurrent_server_starts: ServerStartConcurrency::DEFAULT,
                },
                lsp_servers: vec![LspServerConfig {
                    language_id: LanguageId::from_static("rust"),
                    command: ServerCommand::from_static("nonexistent-command-that-will-fail-12345")
                        .into(),
                    args: crate::config::ServerArgs::default(),
                    env: crate::config::ServerEnv::default(),
                    file_patterns: vec![FilePattern::from_static("**/*.rs")],
                    initialization_options: None,
                    settings: None,
                    timeout_seconds: TimeoutSecs::new(10).unwrap(),
                    request_timeout_seconds: TimeoutSecs::new(10).unwrap(),
                    heuristics: None,
                    name: None,
                    handles: None,
                    indexing: crate::bridge::IndexingPolicy::Auto,
                    start: crate::config::StartPolicy::Eager,
                    idle_stop_seconds: None,
                    client_file_watching: None,
                    root_uri: crate::config::RootUri::Workspace,
                }],
                project_config_status: ProjectConfigStatus::NotIgnored,
                workspace_trust: crate::config::WorkspaceTrust::default(),
            };

            // serve() proceeds to run the MCP server and blocks on the stdio
            // transport until EOF; bound it so the test can't hang if stdin stays
            // open (e.g. under multi-threaded `cargo test`, where several serve()
            // tests share the process stdin).
            let outcome =
                tokio::time::timeout(std::time::Duration::from_secs(2), serve(config)).await;

            match outcome {
                // Still serving after the deadline => it did not fail fast. Good.
                Err(_elapsed) => {}
                // Transport closed cleanly. Also fine.
                Ok(Ok(())) => {}
                // It returned an error: it must not be a fail-fast availability error.
                Ok(Err(err)) => assert!(
                    !matches!(err, Error::AllServersFailedToInit { .. }),
                    "serve() must not fail fast now that LSP init is backgrounded; got: {err:?}"
                ),
            }
        }

        /// #674: dropping the `serve_with` future cancels startup, so a server
        /// still initializing is abandoned and its process killed, instead of
        /// lingering until its init timeout.
        #[tokio::test]
        #[cfg(all(unix, feature = "transport-http"))]
        async fn test_dropping_serve_with_abandons_a_server_still_initializing() {
            use crate::config::{LspServerConfig, ServerStartConcurrency, WorkspaceConfig};

            let dir = tempfile::TempDir::new().unwrap();
            let root = dunce::canonicalize(dir.path()).unwrap();
            let pid_file = root.join("pid");
            let script = format!("echo $$ > {}; exec sleep 600", pid_file.display());
            let config = ServerConfig {
                mcp: crate::config::McpConfig::default(),
                workspace: WorkspaceConfig {
                    roots: vec![crate::config::ConfiguredRoot::new(&root).unwrap()],
                    position_encodings: PositionEncodings::DEFAULT,
                    language_extensions: vec![],
                    heuristics_max_depth: SearchDepth::DEFAULT,
                    max_documents: DocumentLimit::DEFAULT,
                    max_file_size: SizeLimit::DEFAULT,
                    indexing_ready_timeout_seconds: IndexingReadyTimeoutSecs::DEFAULT,
                    max_concurrent_server_starts: ServerStartConcurrency::DEFAULT,
                },
                lsp_servers: vec![LspServerConfig {
                    language_id: LanguageId::from_static("rust"),
                    command: ServerCommand::from_static("sh").into(),
                    args: crate::config::ServerArgs::new(["-c".to_owned(), script]).unwrap(),
                    env: crate::config::ServerEnv::default(),
                    file_patterns: vec![FilePattern::from_static("**/*.rs")],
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
                }],
                project_config_status: ProjectConfigStatus::NotIgnored,
                workspace_trust: crate::config::WorkspaceTrust::default(),
            };
            let http = crate::transport::HttpConfig::new("127.0.0.1:0".parse().unwrap());
            let serving = tokio::spawn(serve_with(config, Transport::Http(http)));

            let pid = tokio::time::timeout(std::time::Duration::from_secs(15), async {
                loop {
                    if let Ok(text) = std::fs::read_to_string(&pid_file)
                        && let Some(pid) = text.trim().parse::<u32>().ok()
                    {
                        break pid;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the server was never spawned");

            serving.abort();
            drop(serving.await);

            let alive = |pid: u32| {
                std::process::Command::new("kill")
                    .args(["-0", &pid.to_string()])
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|status| status.success())
            };
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while alive(pid) {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            })
            .await
            .expect("the abandoned server process is still running");
        }

        #[tokio::test]
        async fn test_serve_starts_with_empty_config() {
            use crate::config::WorkspaceConfig;

            // Server starts in protocol-only mode when no LSP servers are configured.
            // serve() blocks until the MCP transport closes, so it will error with a
            // connection/transport error — not AllServersFailedToInit.
            let config = ServerConfig {
                mcp: crate::config::McpConfig::default(),
                workspace: WorkspaceConfig {
                    roots: vec![crate::config::ConfiguredRoot::new("/tmp/test-workspace").unwrap()],
                    position_encodings: PositionEncodings::DEFAULT,
                    language_extensions: vec![],
                    heuristics_max_depth: SearchDepth::DEFAULT,
                    max_documents: DocumentLimit::DEFAULT,
                    max_file_size: SizeLimit::DEFAULT,
                    indexing_ready_timeout_seconds: IndexingReadyTimeoutSecs::DEFAULT,
                    max_concurrent_server_starts: ServerStartConcurrency::DEFAULT,
                },
                lsp_servers: vec![],
                project_config_status: ProjectConfigStatus::NotIgnored,
                workspace_trust: crate::config::WorkspaceTrust::default(),
            };

            let result = serve(config).await;

            // serve() may succeed or fail with a transport error, but must NOT
            // return AllServersFailedToInit when the config simply has no servers.
            if let Err(ref err) = result {
                assert!(
                    !matches!(err, Error::AllServersFailedToInit { .. }),
                    "serve() must not return AllServersFailedToInit for empty lsp_servers config"
                );
            }
        }

        /// #348 case 1 (tester-flagged coverage gap): proves `serve_with`
        /// itself skips `current_dir()` for an all-absolute
        /// `workspace.roots`, not just that `WorkspaceRoots::from_configured_with`
        /// tolerates an unread cwd when called directly (see
        /// `test_from_configured_ignores_cwd_when_all_absolute` in
        /// `bridge::workspace_roots`, which never exercises `serve_with`'s
        /// wiring). Mutates the process cwd (chdir into a directory,
        /// then remove it -- `current_dir()` reliably fails afterward on
        /// Unix), so it uses the crate-shared `test_support::CwdGuard` --
        /// the same lock/restore-on-drop `config::tests` uses -- rather than
        /// a one-off guard, since both modules' tests mutate cwd and compile
        /// into one binary. Unix-only since removing a directory that is
        /// still a live process's cwd is a Windows-specific error case, not
        /// the same reproducible `current_dir()` failure.
        #[tokio::test]
        #[cfg(unix)]
        async fn test_serve_with_all_absolute_roots_skips_current_dir() {
            use crate::config::WorkspaceConfig;
            use crate::test_support::CwdGuard;

            // Kept alive for the whole test so the configured workspace root
            // stays a valid, existing absolute directory distinct from the
            // cwd this test is about to remove.
            let workspace_root_dir = tempfile::TempDir::new().unwrap();
            let workspace_root = dunce::canonicalize(workspace_root_dir.path()).unwrap();

            let doomed_cwd = tempfile::TempDir::new().unwrap();
            let _guard = CwdGuard::enter(doomed_cwd.path());
            doomed_cwd.close().unwrap();

            let config = ServerConfig {
                mcp: crate::config::McpConfig::default(),
                workspace: WorkspaceConfig {
                    roots: vec![crate::config::ConfiguredRoot::new(workspace_root).unwrap()],
                    position_encodings: PositionEncodings::DEFAULT,
                    language_extensions: vec![],
                    heuristics_max_depth: SearchDepth::DEFAULT,
                    max_documents: DocumentLimit::DEFAULT,
                    max_file_size: SizeLimit::DEFAULT,
                    indexing_ready_timeout_seconds: IndexingReadyTimeoutSecs::DEFAULT,
                    max_concurrent_server_starts: ServerStartConcurrency::DEFAULT,
                },
                lsp_servers: vec![],
                project_config_status: ProjectConfigStatus::NotIgnored,
                workspace_trust: crate::config::WorkspaceTrust::default(),
            };

            // serve() with no LSP servers configured blocks on the stdio
            // transport, same as `test_serve_starts_with_empty_config`;
            // bound it so the test can't hang.
            let outcome =
                tokio::time::timeout(std::time::Duration::from_secs(2), serve(config)).await;

            match outcome {
                // Still serving after the deadline => it did not fail fast. Good.
                Err(_elapsed) => {}
                // Transport closed cleanly. Also fine.
                Ok(Ok(())) => {}
                // It returned an error: it must not be the `current_dir()`
                // failure this test set up (`ErrorKind::NotFound` from the
                // removed cwd). Narrowed to that specific `io::ErrorKind`
                // rather than any `Error::Io`, since the latter would also
                // match an unrelated IO error from the stdio transport
                // within the timeout window.
                Ok(Err(err)) => assert!(
                    !matches!(&err, Error::Io(e) if e.kind() == std::io::ErrorKind::NotFound),
                    "serve() must not need a working process cwd for an all-absolute \
                     workspace.roots; got: {err:?}"
                ),
            }
        }

        /// #282: a `ServerConfig` built programmatically (not via `load`/
        /// `load_from`, which already run `validate()`) previously skipped
        /// validation entirely, so `serve`/`serve_with` never rejected it —
        /// misconfiguration only surfaced later as silent accessor-level
        /// clamping. `serve` delegates straight to `serve_with`, so
        /// exercising it here also covers `serve_with`'s own `validate()`
        /// call. `validate()` runs before any LSP spawn or transport setup,
        /// so this returns immediately without needing a timeout guard.
        #[tokio::test]
        async fn test_serve_rejects_invalid_caller_supplied_config() {
            use crate::config::{LspServerConfig, ServerStartConcurrency, WorkspaceConfig};

            let config = ServerConfig {
                mcp: crate::config::McpConfig::default(),
                workspace: WorkspaceConfig {
                    roots: vec![],
                    position_encodings: PositionEncodings::DEFAULT,
                    language_extensions: vec![],
                    heuristics_max_depth: SearchDepth::DEFAULT,
                    max_documents: DocumentLimit::DEFAULT,
                    max_file_size: SizeLimit::DEFAULT,
                    indexing_ready_timeout_seconds: IndexingReadyTimeoutSecs::DEFAULT,
                    max_concurrent_server_starts: ServerStartConcurrency::DEFAULT,
                },
                lsp_servers: vec![LspServerConfig {
                    language_id: LanguageId::from_static("rust"),
                    command: ServerCommand::from_static("rust-analyzer").into(),
                    args: crate::config::ServerArgs::default(),
                    env: crate::config::ServerEnv::default(),
                    file_patterns: vec![FilePattern::from_static("**/*.rs")],
                    initialization_options: None,
                    settings: None,
                    timeout_seconds: TimeoutSecs::new(10).unwrap(),
                    request_timeout_seconds: TimeoutSecs::new(10).unwrap(),
                    heuristics: None,
                    name: None,
                    handles: None,
                    indexing: crate::bridge::IndexingPolicy::Auto,
                    start: crate::config::StartPolicy::Eager,
                    idle_stop_seconds: None,
                    client_file_watching: None,
                    root_uri: crate::config::RootUri::Workspace,
                }],
                project_config_status: ProjectConfigStatus::NotIgnored,
                workspace_trust: crate::config::WorkspaceTrust::untrusted([
                    crate::config::ServerId::from_static("not-configured"),
                ]),
            };

            // `validate()` runs before any spawn/transport work and should
            // return immediately; bound it anyway so a regression that lets
            // an invalid config reach the stdio transport fails fast with a
            // clear timeout instead of hanging nextest for the default 120s
            // (mirroring the guard on `test_serve_degrades_when_all_servers_fail_to_spawn`).
            let outcome =
                tokio::time::timeout(std::time::Duration::from_secs(2), serve(config)).await;

            match outcome {
                Err(elapsed) => panic!(
                    "serve() must reject the invalid config immediately, not hang until \
                     timeout: {elapsed}"
                ),
                Ok(result) => assert_matches!(
                    result,
                    Err(Error::Config(_)),
                    "serve() must reject a caller-supplied config that allows an unconfigured server \
                     via Error::Config, matching the load_from path; got: {result:?}"
                ),
            }
        }
    }
}
