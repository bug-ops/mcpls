//! LSP server lifecycle management.
//!
//! This module handles the complete lifecycle of an LSP server:
//! 1. Spawn server process
//! 2. Initialize → initialized handshake
//! 3. Capability negotiation
//! 4. Active request handling
//! 5. Graceful shutdown sequence

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use lsp_types::{
    ClientCapabilities, ClientInfo, CompletionItemKind, DidChangeConfigurationNotification,
    DidChangeConfigurationParams, DidChangeWatchedFilesClientCapabilities, ExitNotification,
    GeneralClientCapabilities, InitializeParams, InitializeRequest, InitializeResult,
    InitializedNotification, InitializedParams, PositionEncodingKind, Request,
    ResourceOperationKind, ServerCapabilities, ShutdownRequest, StaleRequestSupportOptions,
    SymbolKind, WorkspaceFolder,
};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::{Duration, Instant, timeout, timeout_at};
use tracing::{debug, info, warn};

use crate::bridge::{WorkspaceRoots, try_path_to_uri};
use crate::config::{
    BuiltinServer, CommandStem, InitializationOptions, InstanceScope, LspServerConfig, LspSettings,
    PositionEncodings, RootConsent, RootUri, ServerCommand, launch_defaults,
};
use crate::error::{
    BackgroundTask, Error, ErrorChain, InitFailureHint, InitPhase, Result, ServerSpawnFailure,
    StartupFailure, StdioStream, UntrustedRefusal,
};
use crate::lsp::client::{LspClient, SHUTDOWN_TIMEOUT};
#[cfg(unix)]
use crate::lsp::process::Binding;
use crate::lsp::process::ServerProcess;
#[cfg(unix)]
use crate::lsp::process::{MarkFailure, MarkOutcome};
use crate::lsp::stderr::{EofWait, StderrCapture};
use crate::lsp::transport::LspTransport;
use crate::lsp::types::LspNotification;
use crate::lsp::vetting::UntrustedVetting;
use crate::lsp::watch_baseline::{
    BASELINE_DEADLINE, BASELINE_SETTLE, BaselineSetup, WatchBaseline,
};
use crate::lsp::watched_files::{FileWatching, WatchRegistry, WatchSignal};
use crate::lsp::{
    CONTENT_MODIFIED_RETRY_METHODS, ManagedEnvVar, NotificationInbox, NotificationSink, ParentEnv,
    process_env, tsserver_pin,
};
use crate::redaction::Redactions;
use crate::util::on_blocking_pool;

/// Environment variables passed through to a spawned LSP server even though
/// its environment is otherwise cleared.
///
/// `PATH` lets the server resolve its own toolchain (e.g. rustup shims, venv
/// binaries); `HOME`/`USERPROFILE` and `TMPDIR`/`TEMP`/`TMP` let it find user
/// config/cache and scratch directories.
///
/// This list is not exhaustive: session-specific values that cannot be
/// hardcoded into a static [`LspServerConfig::env`] table (e.g.
/// `SSH_AUTH_SOCK`, which changes every login session) have no way through
/// today. See [`LspServerConfig::env`] for the config-level override/addition
/// mechanism this list feeds into.
const ENV_PASSTHROUGH: &[&str] = &[
    ManagedEnvVar::Path.name(),
    ManagedEnvVar::Home.name(),
    ManagedEnvVar::UserProfile.name(),
    "TMPDIR",
    "TEMP",
    "TMP",
];

/// Upper bound [`LspServer::shutdown`] waits for the child process to exit on
/// its own after sending the LSP `exit` notification, before falling back to
/// killing its process tree. Only the leader is awaited here.
const CHILD_EXIT_GRACE: Duration = Duration::from_secs(3);

/// Least time the final process-tree sweep may take even when the shutdown
/// deadline is already spent, so a whole shutdown stays within
/// `SHUTDOWN_TIMEOUT` plus this.
const MIN_SWEEP_BUDGET: Duration = Duration::from_secs(3);

/// How long [`LspServer::terminate`] lets the leader process exit on its own
/// after the `shutdown` handshake, before the process tree is killed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitGrace {
    /// Up to the rest of the handshake budget, at most [`CHILD_EXIT_GRACE`]
    /// (normal shutdown).
    WithinBudget,
    /// A server that answered `shutdown` may take this long to exit, since a
    /// healthy server can be slow to flush; one that did not answer is killed
    /// at once.
    IfAnswered(Duration),
}

/// How the `shutdown` handshake ended, computed once from its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Handshake {
    /// `shutdown` was answered and `exit` was sent.
    ExitSent,
    /// Escaping descendants could not be marked, so `exit` was withheld and
    /// the tree is terminated at once.
    #[cfg(unix)]
    ExitWithheld(MarkFailure),
    /// The handshake failed or was cut short before `exit`.
    Failed,
}

impl Handshake {
    const fn exit_withheld(self) -> bool {
        match self {
            #[cfg(unix)]
            Self::ExitWithheld(_) => true,
            Self::ExitSent | Self::Failed => false,
        }
    }
}

/// How long the leader process is given to exit on its own after the
/// handshake, with `remaining` of the shutdown budget left. `answered` is the
/// merged result of the handshake and the message loop's stop.
///
/// The wait covers a server that was sent no `exit` as well: closing the
/// client's stdin ends the server's input, which a well-behaved server treats
/// as `exit`. Only a withheld `exit` skips it.
fn child_exit_wait(
    grace: ExitGrace,
    handshake: Handshake,
    answered: &Result<()>,
    remaining: Duration,
) -> Duration {
    match grace {
        _ if handshake.exit_withheld() => Duration::ZERO,
        ExitGrace::WithinBudget => remaining.min(CHILD_EXIT_GRACE),
        ExitGrace::IfAnswered(grace) if answered.is_ok() => grace,
        ExitGrace::IfAnswered(_) => Duration::ZERO,
    }
}

/// How long a failed `initialize` waits for the child to be reaped before
/// concluding it is still running and keeping the original error.
const EARLY_EXIT_PROBE: Duration = Duration::from_millis(500);

/// Capacity of the diagnostics/log/showMessage notification channel (P3).
///
/// Raised from the pre-#422 value of 64: P1 makes mcpls advertise
/// `window.workDoneProgress`, so a server may now attach progress reporting
/// to ordinary request capabilities too, raising overall notification
/// volume generally even though progress itself moved to its own
/// [`LIFECYCLE_CHANNEL_CAPACITY`] lane.
const NOTIFICATION_CHANNEL_CAPACITY: usize = 256;

/// Capacity of the lifecycle channel (P3): `$/progress` `begin`/`end`
/// frames plus `Other` (rust-analyzer's `experimental/serverStatus`).
///
/// O(phases), not O(reports): a `$/progress` `report` frame is filtered out
/// before it ever reaches this channel (see
/// `lsp::client::LspClient::message_loop_inner`), so this only needs to hold
/// a handful of `begin`/`end` transitions even for a server with several
/// concurrent operations, not a `report`-per-package stream like gopls can
/// produce.
const LIFECYCLE_CHANNEL_CAPACITY: usize = 128;

/// Every symbol kind defined by LSP 3.17 and understood by mcpls, with the
/// lowercase name a `workspace/symbol` `kind_filter` accepts for it.
///
/// Single source of truth for both the `initialize` request's `value_set`
/// and the `kind_filter` validation in `bridge::translator::symbols`.
pub const SUPPORTED_SYMBOL_KINDS: [(SymbolKind, &str); 26] = [
    (SymbolKind::File, "file"),
    (SymbolKind::Module, "module"),
    (SymbolKind::Namespace, "namespace"),
    (SymbolKind::Package, "package"),
    (SymbolKind::Class, "class"),
    (SymbolKind::Method, "method"),
    (SymbolKind::Property, "property"),
    (SymbolKind::Field, "field"),
    (SymbolKind::Constructor, "constructor"),
    (SymbolKind::Enum, "enum"),
    (SymbolKind::Interface, "interface"),
    (SymbolKind::Function, "function"),
    (SymbolKind::Variable, "variable"),
    (SymbolKind::Constant, "constant"),
    (SymbolKind::String, "string"),
    (SymbolKind::Number, "number"),
    (SymbolKind::Boolean, "boolean"),
    (SymbolKind::Array, "array"),
    (SymbolKind::Object, "object"),
    (SymbolKind::Key, "key"),
    (SymbolKind::Null, "null"),
    (SymbolKind::EnumMember, "enummember"),
    (SymbolKind::Struct, "struct"),
    (SymbolKind::Event, "event"),
    (SymbolKind::Operator, "operator"),
    (SymbolKind::TypeParameter, "typeparameter"),
];

/// The kinds of [`SUPPORTED_SYMBOL_KINDS`] as the `initialize` request lists them.
fn advertised_symbol_kinds() -> Vec<SymbolKind> {
    SUPPORTED_SYMBOL_KINDS
        .iter()
        .map(|&(kind, _)| kind)
        .collect()
}

/// Every LSP 3.17 completion item kind, which the result passes through as a number.
fn advertised_completion_item_kinds() -> Vec<CompletionItemKind> {
    (1..=25_u32).map(CompletionItemKind::from).collect()
}

/// Windows-only additions to [`ENV_PASSTHROUGH`].
///
/// `SystemRoot`/`SystemDrive`/`windir` are required by the Windows process
/// loader itself; `APPDATA`/`LOCALAPPDATA` are read by the Node-based default
/// servers (pyright, typescript-language-server) for global config and
/// cache; the rest are conventionally expected by Windows child processes.
/// `NoDefaultCurrentDirectoryInExePath` passes through so a user who set it to
/// keep the current directory out of executable lookups is not overridden by
/// the environment clearing.
#[cfg(windows)]
const ENV_PASSTHROUGH_WINDOWS: &[&str] = &[
    ManagedEnvVar::NoDefaultCurrentDirectoryInExePath.name(),
    "SystemRoot",
    "SystemDrive",
    "windir",
    "APPDATA",
    "LOCALAPPDATA",
    "ProgramData",
    "ProgramFiles",
    "COMSPEC",
    "PATHEXT",
    "NUMBER_OF_PROCESSORS",
    "USERNAME",
];

/// State of an LSP server connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerState {
    /// Server has not been initialized.
    Uninitialized,
    /// Server is currently initializing.
    Initializing,
    /// Server is ready to handle requests.
    Ready,
    /// Server is shutting down.
    ShuttingDown,
    /// Server has been shut down.
    Shutdown,
}

impl ServerState {
    /// Check if the server is ready to handle requests.
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }
}

/// Where a spawned server's working directory is.
///
/// A closed type so a spawn never silently depends on the working directory
/// mcpls itself happens to have.
///
/// # Examples
///
/// ```
/// use std::path::PathBuf;
///
/// use mcpls_core::lsp::ChildWorkingDir;
///
/// assert_eq!(ChildWorkingDir::default(), ChildWorkingDir::Inherit);
/// let fixed = ChildWorkingDir::Fixed(PathBuf::from("project"));
/// assert_ne!(fixed, ChildWorkingDir::Inherit);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ChildWorkingDir {
    /// The server inherits mcpls's working directory.
    #[default]
    Inherit,
    /// The server starts in this directory.
    Fixed(PathBuf),
}

/// Whether a server belongs to an untrusted workspace, and if so what it was
/// vetted against.
#[derive(Debug, Clone)]
pub enum SpawnTrust {
    /// The server runs as configured.
    Trusted,
    /// The boundary the argument backstop and the tsserver pin are evaluated
    /// against again before every spawn, and the command as configured.
    Untrusted(UntrustedVetting),
}

impl SpawnTrust {
    /// What an untrusted server is vetted against; `None` for a trusted one.
    pub const fn vetting(&self) -> Option<&UntrustedVetting> {
        match self {
            Self::Trusted => None,
            Self::Untrusted(vetting) => Some(vetting),
        }
    }
}

/// Whether `initialize` carries `rootUri` for a server, decided in one place
/// for the handshake, the tsserver warnings and the failure hints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootUriDisposition {
    /// `rootUri` names the first workspace folder of the server.
    Sent,
    /// The entry's `root_uri` is `none`, or there is no workspace root.
    Withheld,
    /// The entry asks for the root, and untrusted mode withholds it.
    WithheldUntrusted,
}

impl RootUriDisposition {
    /// The disposition for an entry with `root_uri` under `trust` and `roots`.
    pub fn of(root_uri: RootUri, trust: &SpawnTrust, roots: &WorkspaceRoots) -> Self {
        match root_uri {
            RootUri::None => Self::Withheld,
            RootUri::Workspace | RootUri::PerRoot if roots.canonical().is_empty() => Self::Withheld,
            RootUri::Workspace | RootUri::PerRoot
                if trust
                    .vetting()
                    .is_some_and(|vetting| vetting.root_consent() == RootConsent::Withhold) =>
            {
                Self::WithheldUntrusted
            }
            RootUri::Workspace | RootUri::PerRoot => Self::Sent,
        }
    }
}

/// A [`ServerInitConfig`] that [`ServerInitConfig::for_respawn`] vetted, so a
/// respawn spawns exactly what was checked. The spawn still re-runs the
/// argument backstop on purpose (#736): a workspace file can become
/// executable between vetting and spawn.
#[derive(Debug, Clone)]
pub struct VettedInitConfig(ServerInitConfig);

impl VettedInitConfig {
    /// The vetted config.
    pub(crate) fn into_inner(self) -> ServerInitConfig {
        self.0
    }
}

impl std::ops::Deref for VettedInitConfig {
    type Target = ServerInitConfig;

    fn deref(&self) -> &ServerInitConfig {
        &self.0
    }
}

/// Configuration for LSP server initialization.
///
/// Built by [`Self::new`]; the fields are private so the effective
/// `initialization_options` live in exactly one place, the
/// [`LspServerConfig`] this was built from.
#[derive(Debug, Clone)]
pub struct ServerInitConfig {
    server_config: LspServerConfig,
    workspace_roots: WorkspaceRoots,
    position_encodings: PositionEncodings,
    redactions: Arc<Redactions>,
    child_working_dir: ChildWorkingDir,
    /// The tsserver pin mcpls chose, as opposed to one the user configured, so
    /// a respawn can tell a pin that went stale (the install moved) from the
    /// user's own `tsserver.path`, which is never second-guessed.
    auto_pin: Option<PathBuf>,
    trust: SpawnTrust,
    /// The roots this server covers when it is an instance of a `per_root`
    /// entry; `None` covers all of them.
    instance: Option<InstanceScope>,
    /// Wakes the file watcher when this server's registrations change; unset
    /// while no watcher listens.
    watch_signal: Option<WatchSignal>,
    /// What a spawn needs to record the files before the server starts; unset
    /// while no watcher listens.
    baseline: Option<BaselineSetup>,
}

impl ServerInitConfig {
    /// Builds the config a server is spawned from.
    ///
    /// `server_config` must already carry the *effective* initialization
    /// options (for example with the tsserver pin applied): they are sent as
    /// they are and are the only copy.
    ///
    /// `position_encodings` is the preference order from
    /// [`crate::config::WorkspaceConfig::position_encodings`], sent as
    /// `capabilities.general.positionEncodings` during [`LspServer::spawn`]'s
    /// `initialize` handshake. `redactions` holds the secrets of every
    /// configured server, hidden in this server's output;
    /// [`LspServer::spawn`] adds the secrets of this server's own
    /// configuration and current environment, so an empty set still hides
    /// them, and `serve` fills it with the secrets of every configured server
    /// so a server that echoes another's secret has it hidden too.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::Arc;
    ///
    /// use mcpls_core::bridge::WorkspaceRoots;
    /// use mcpls_core::config::{LspServerConfig, PositionEncodings};
    /// use mcpls_core::lsp::{ChildWorkingDir, ServerInitConfig};
    ///
    /// let config = ServerInitConfig::new(
    ///     LspServerConfig::rust_analyzer(),
    ///     WorkspaceRoots::default(),
    ///     PositionEncodings::DEFAULT,
    ///     Arc::default(),
    /// );
    /// assert_eq!(config.child_working_dir(), &ChildWorkingDir::Inherit);
    /// ```
    #[must_use]
    pub const fn new(
        server_config: LspServerConfig,
        workspace_roots: WorkspaceRoots,
        position_encodings: PositionEncodings,
        redactions: Arc<Redactions>,
    ) -> Self {
        Self {
            server_config,
            workspace_roots,
            position_encodings,
            redactions,
            child_working_dir: ChildWorkingDir::Inherit,
            auto_pin: None,
            trust: SpawnTrust::Trusted,
            instance: None,
            watch_signal: None,
            baseline: None,
        }
    }

    /// This config serving only the roots of `instance`.
    #[must_use]
    pub(crate) fn with_instance(mut self, instance: Option<InstanceScope>) -> Self {
        self.instance = instance;
        self
    }

    /// The part of the workspace this server is one instance for.
    pub(crate) const fn instance(&self) -> Option<&InstanceScope> {
        self.instance.as_ref()
    }

    /// The roots sent as `workspaceFolders`, the one `rootUri` names first:
    /// all of them, or those assigned to this instance.
    pub(crate) fn folders(&self) -> Cow<'_, WorkspaceRoots> {
        self.instance
            .as_ref()
            .map_or(Cow::Borrowed(&self.workspace_roots), |instance| {
                Cow::Owned(WorkspaceRoots::of_canonical(instance.folders()))
            })
    }

    /// This config with the signal its connections raise when their watched
    /// files change.
    #[must_use]
    pub(crate) fn with_watch_signal(mut self, signal: WatchSignal) -> Self {
        self.watch_signal = Some(signal);
        self
    }

    /// This config recording the files before each spawn, for the first sweeps
    /// of its connections.
    #[must_use]
    pub(crate) fn with_baseline(mut self, setup: BaselineSetup) -> Self {
        self.baseline = Some(setup);
        self
    }

    /// The registry of a new connection, when it is offered file watching and
    /// a watcher listens for it, holding `baseline`: the files as they were
    /// before the server started.
    fn watch_registry_from(&self, baseline: Option<WatchBaseline>) -> Option<Arc<WatchRegistry>> {
        let signal = self.watch_signal.clone()?;
        if self.file_watching() != FileWatching::Enabled {
            return None;
        }
        let has_baseline = baseline.is_some();
        let mut registry = WatchRegistry::new(self.workspace_roots().clone(), signal);
        if let Some(instance) = self
            .instance
            .as_ref()
            .filter(|instance| instance.is_split())
        {
            registry = registry.with_folders(instance.folders());
        }
        if let Some(baseline) = baseline {
            registry = registry.with_baseline(baseline);
        }
        if let Some(setup) = &self.baseline {
            registry = registry.with_registered_flag(setup.history().record());
        }
        let registry = Arc::new(registry);
        if has_baseline {
            registry.expire_baseline();
        }
        Some(registry)
    }

    /// The files as they are before a server starts, when its first sweeps may
    /// need them: on Unix, with a watcher listening, and unless the previous
    /// connection of this server never registered one.
    async fn record_baseline(&self) -> Option<WatchBaseline> {
        let setup = self.baseline.as_ref()?;
        if !cfg!(unix)
            || self.watch_signal.is_none()
            || self.file_watching() != FileWatching::Enabled
            || !setup.history().wants_baseline()
        {
            return None;
        }
        let probe = setup.probe();
        let roots = self.folders().into_owned();
        let walk = on_blocking_pool(BackgroundTask::FileWatch, move || probe(&roots));
        let baseline = match tokio::time::timeout(BASELINE_DEADLINE, walk).await {
            Ok(Ok(Some(baseline))) if !baseline.is_empty() => baseline,
            Ok(Ok(Some(_))) => return None,
            Ok(Ok(None)) | Err(_) => {
                setup.history().mark_too_large();
                debug!("the workspace could not be recorded in time before the spawn");
                return None;
            }
            Ok(Err(error)) => {
                debug!(error = %ErrorChain(&error), "could not record the files before the spawn");
                return None;
            }
        };
        tokio::time::sleep(BASELINE_SETTLE).await;
        Some(baseline)
    }

    fn root_uri_disposition(&self) -> RootUriDisposition {
        RootUriDisposition::of(
            self.server_config.root_uri,
            &self.trust,
            &self.workspace_roots,
        )
    }

    /// Whether a connection of this server is offered
    /// `workspace/didChangeWatchedFiles`.
    pub(crate) fn file_watching(&self) -> FileWatching {
        FileWatching::resolve(
            &self.trust,
            self.server_config.client_file_watching,
            &CommandStem::of(self.server_config.command.server_command().as_str()),
        )
    }

    /// This config with the given trust; an untrusted server's arguments must
    /// keep clear of the boundary its vetting holds (see [`Self::vet_arguments`]).
    #[must_use]
    pub(crate) fn with_trust(mut self, trust: SpawnTrust) -> Self {
        self.trust = trust;
        self
    }

    /// Re-runs the untrusted argument backstop on the arguments the server
    /// would be spawned with; trusted configs are never vetted.
    ///
    /// A workspace file can become executable after the plan admitted the
    /// server, so every spawn (startup, respawn, restart) checks again.
    /// Walks the file system, so async callers use
    /// [`Self::vet_arguments_off_runtime`].
    ///
    /// # Errors
    ///
    /// [`Error::ServerFailedToStart`] with the untrusted-mode refusal when an
    /// argument now names an executable inside the workspace.
    pub(crate) fn vet_arguments(&self) -> Result<()> {
        let Some(vetting) = self.trust.vetting() else {
            return Ok(());
        };
        vetting
            .boundary()
            .refuse_arguments(
                &self.server_config.args,
                &self.child_working_dir,
                self.server_config.env.host(),
            )
            .map_err(|refusal| self.refusal(refusal))
    }

    /// [`Self::vet_arguments`] on the blocking pool, skipped for a trusted
    /// config.
    pub(crate) async fn vet_arguments_off_runtime(&self) -> Result<()> {
        if self.trust.vetting().is_none() {
            return Ok(());
        }
        self.on_planning_pool(Self::vet_arguments).await
    }

    /// Runs the blocking `plan` on a clone of this config on the blocking pool.
    async fn on_planning_pool<T: Send + 'static>(
        &self,
        plan: impl FnOnce(&Self) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let config = self.clone();
        on_blocking_pool(BackgroundTask::ServerPlanning, move || plan(&config)).await?
    }

    /// This config with `tsserver` recorded as the pin mcpls chose.
    #[must_use]
    pub(crate) fn with_auto_pin(mut self, tsserver: PathBuf) -> Self {
        self.auto_pin = Some(tsserver);
        self
    }

    /// This config with the child started in `dir`.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::path::PathBuf;
    /// use std::sync::Arc;
    ///
    /// use mcpls_core::bridge::WorkspaceRoots;
    /// use mcpls_core::config::{LspServerConfig, PositionEncodings};
    /// use mcpls_core::lsp::{ChildWorkingDir, ServerInitConfig};
    ///
    /// let dir = ChildWorkingDir::Fixed(PathBuf::from("project"));
    /// let config = ServerInitConfig::new(
    ///     LspServerConfig::rust_analyzer(),
    ///     WorkspaceRoots::default(),
    ///     PositionEncodings::DEFAULT,
    ///     Arc::default(),
    /// )
    /// .with_child_working_dir(dir.clone());
    /// assert_eq!(config.child_working_dir(), &dir);
    /// ```
    #[must_use]
    pub fn with_child_working_dir(mut self, dir: ChildWorkingDir) -> Self {
        self.child_working_dir = dir;
        self
    }

    /// The server's configuration, carrying the effective initialization options.
    #[must_use]
    pub const fn server_config(&self) -> &LspServerConfig {
        &self.server_config
    }

    /// The workspace roots of the run. An instance of a `per_root` entry sends
    /// only the ones assigned to it as `workspaceFolders`.
    #[must_use]
    pub const fn workspace_roots(&self) -> &WorkspaceRoots {
        &self.workspace_roots
    }

    /// The position encoding preference order offered to the server.
    #[must_use]
    pub const fn position_encodings(&self) -> &PositionEncodings {
        &self.position_encodings
    }

    /// The secrets hidden in this server's output.
    #[must_use]
    pub const fn redactions(&self) -> &Arc<Redactions> {
        &self.redactions
    }

    /// Where the child process starts.
    #[must_use]
    pub const fn child_working_dir(&self) -> &ChildWorkingDir {
        &self.child_working_dir
    }

    /// Mutable access to the server config, for tests that adjust a fixture.
    #[cfg(test)]
    pub(crate) const fn server_config_mut(&mut self) -> &mut LspServerConfig {
        &mut self.server_config
    }

    /// The tsserver this config pins through `initialization_options.tsserver.path`.
    #[must_use]
    pub fn pinned_tsserver(&self) -> Option<PathBuf> {
        tsserver_pin::configured_tsserver_path(self.server_config.initialization_options.as_ref())
    }

    /// The config a respawn of this server spawns from.
    ///
    /// Called by a restart before it stops the running server and by every
    /// other respawn right before it spawns; the filesystem work runs on the
    /// blocking pool and only for an auto-pinned or untrusted server. The
    /// result is what the respawn spawns; the spawn re-runs the argument
    /// backstop on purpose (#736).
    ///
    /// In untrusted mode the argument backstop runs again
    /// ([`Self::vet_arguments`]). A tsserver pin mcpls chose whose canonical
    /// path changed (the install was upgraded, moved or retargeted through a
    /// symlink) is resolved again and, in untrusted mode, checked against the
    /// boundary it was first vetted against. A pin the user configured is kept
    /// as is.
    ///
    /// # Errors
    ///
    /// [`Error::ServerFailedToStart`] with an untrusted-mode refusal when the
    /// tsserver now resolves inside the workspace, the server is now
    /// launched in a way no tsserver can be pinned for (the same two checks
    /// startup makes), or an argument now names an executable inside the
    /// workspace.
    pub(crate) async fn for_respawn(&self) -> Result<VettedInitConfig> {
        if self.auto_pin.is_none() && self.trust.vetting().is_none() {
            return Ok(VettedInitConfig(self.clone()));
        }
        self.on_planning_pool(Self::plan_respawn).await
    }

    /// The blocking half of [`Self::for_respawn`]: canonicalizes the pin and
    /// re-plans the tsserver, so it runs on the blocking pool.
    pub(crate) fn plan_respawn(&self) -> Result<VettedInitConfig> {
        self.vet_arguments()?;
        let pin_is_current = self
            .auto_pin
            .as_ref()
            .is_none_or(|pin| dunce::canonicalize(pin).ok().as_ref() == Some(pin));
        if pin_is_current {
            self.recheck_user_pin()?;
            return Ok(VettedInitConfig(self.clone()));
        }
        let mut unpinned = self.server_config.clone();
        unpinned.initialization_options = None;
        let plan = tsserver_pin::plan_typescript(unpinned, process_env);
        if let Some(vetting) = self.trust.vetting() {
            plan.vet_untrusted(vetting)
                .map_err(|refusal| self.refusal(refusal))?;
        }
        let (server_config, auto_pin) = plan.apply(&self.workspace_roots, &self.trust);
        Ok(VettedInitConfig(Self {
            server_config,
            auto_pin,
            ..self.clone()
        }))
    }

    /// A server that got `rootUri` by consent and relies on the user's
    /// `tsserver.path` must not be spawned once that path stops being usable,
    /// since it would run the workspace's tsserver instead.
    fn recheck_user_pin(&self) -> Result<()> {
        let Some(vetting) = self.trust.vetting().filter(|vetting| {
            self.auto_pin.is_none() && vetting.root_consent() == RootConsent::Send
        }) else {
            return Ok(());
        };
        tsserver_pin::plan_typescript(self.server_config.clone(), process_env)
            .vet_untrusted(vetting)
            .map_err(|refusal| self.refusal(refusal))
    }

    fn refusal(&self, refusal: UntrustedRefusal) -> Error {
        Error::ServerFailedToStart(Box::new(ServerSpawnFailure {
            server_id: self.server_config.id(),
            language_id: self.server_config.language_id.clone(),
            command: self.server_config.command.server_command().clone(),
            reason: StartupFailure::RefusedUntrustedWorkspace(refusal),
        }))
    }
}

/// The terminal outcome of starting one configured server.
///
/// A closed type so a settled server is either running or has a recorded
/// failure, never both and never neither.
#[derive(Debug)]
pub enum ServerStartOutcome {
    /// The server initialized and is ready to register.
    Started(Box<SpawnedServer>),
    /// The server failed to start.
    Failed(ServerSpawnFailure),
}

/// The two inbound notification lanes of a spawned server.
///
/// Handed out once, together with the server, by [`LspServer::spawn`]: a pump
/// owns them from then on, so a lane cannot be taken twice or left behind.
#[derive(Debug)]
pub struct ServerLanes {
    /// Diagnostics mailbox plus the log and `showMessage` frames
    /// ([`crate::lsp::ServerMessage`]). `textDocument/publishDiagnostics` is coalesced per
    /// file and a publish the mailbox cannot hold is reported as lost instead
    /// of being dropped (see [`crate::lsp::PublishReader`]).
    pub notifications: NotificationInbox,
    /// The lifecycle lane: `$/progress` `begin`/`end` frames and unrecognized
    /// notifications (which carry e.g. rust-analyzer's
    /// `experimental/serverStatus`), kept separate from the notification lane
    /// so a high-volume diagnostics publisher can never starve out a
    /// workspace-readiness signal, or vice versa.
    pub lifecycle: mpsc::Receiver<LspNotification>,
}

/// A freshly initialized server together with its inbound lanes.
#[derive(Debug)]
pub struct SpawnedServer {
    /// The running server.
    pub server: LspServer,
    /// Its notification lanes, to be drained by a pump.
    pub lanes: ServerLanes,
}

/// Managed LSP server instance with capabilities and encoding.
pub struct LspServer {
    client: LspClient,
    capabilities: ServerCapabilities,
    position_encoding: PositionEncodingKind,
    /// Child process handle. Kept alive for process lifetime management and
    /// queried by [`Self::has_exited`] to detect a crash. [`LspServer::shutdown`]
    /// waits for it to exit after sending `exit`; otherwise, or if that wait
    /// times out, dropping it terminates the process via SIGKILL
    /// (`kill_on_drop`). The process is also bound to the mcpls process
    /// lifetime (see [`ServerProcess`]), so it dies with mcpls on any exit.
    ///
    /// `None` only for test fixtures that never spawn a real server process
    /// (see `crate::test_lsp`, `Self::new_for_test_with_encoding`) --
    /// [`Self::spawn`] always populates this with `Some`.
    child: Option<ServerProcess>,
    /// Config this server was spawned from; the single source of its routing
    /// identity, respawn config and indexing policy.
    init_config: ServerInitConfig,
}

impl std::fmt::Debug for LspServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LspServer")
            .field("client", &self.client)
            .field("capabilities", &self.capabilities)
            .field("position_encoding", &self.position_encoding)
            .field("child", &"<process>")
            .field("id", &self.init_config.server_config.id())
            .finish()
    }
}

/// Resolve one environment variable as the spawned server would see it:
/// the server config's `env` override wins, otherwise the parent value.
///
/// `parent_env` is injected so callers and tests need not touch the real
/// process environment.
pub fn child_env_var(
    config: &LspServerConfig,
    key: &str,
    parent_env: impl ParentEnv,
) -> Option<std::ffi::OsString> {
    config
        .env
        .get(key)
        .map(std::ffi::OsString::from)
        .or_else(|| parent_env(key))
}

impl LspServer {
    /// The config this server was spawned from.
    pub(crate) const fn init_config(&self) -> &ServerInitConfig {
        &self.init_config
    }

    /// Replace the config a respawn of this server would use.
    #[cfg(test)]
    pub(crate) fn set_init_config(&mut self, config: ServerInitConfig) {
        self.init_config = config;
    }

    /// Spawn and initialize LSP server, returning it with its notification
    /// lanes.
    ///
    /// This performs the complete initialization sequence:
    /// 1. Spawns the LSP server as a child process
    /// 2. Sends initialize request with client capabilities
    /// 3. Receives server capabilities from initialize response
    /// 4. Sends initialized notification
    /// 5. Sends `workspace/didChangeConfiguration` with the configured
    ///    settings (null when unset), which servers that wait for a
    ///    configuration push (pyright) need before they answer requests
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Server process fails to spawn
    /// - Initialize request fails or times out
    /// - Server returns error during initialization
    /// - The `initialized` or `workspace/didChangeConfiguration` notification
    ///   cannot be written ([`Error::LspInitFailed`])
    pub async fn spawn(config: ServerInitConfig) -> Result<SpawnedServer> {
        // Repeated on purpose: a workspace file can become executable between plan and spawn (#736).
        config.vet_arguments_off_runtime().await?;
        let own = Redactions::for_server(config.server_config(), current_environment());
        let redactions = Arc::new(Redactions::union([config.redactions().as_ref(), &own]));
        Self::log_spawn(config.server_config(), &redactions);

        let command = Self::build_command(
            config.server_config(),
            config.child_working_dir(),
            process_env,
        );

        // Log allowlist presence and an override count only — never the
        // configured keys themselves, since `config.server_config.env` may
        // hold secret-bearing names (e.g. `AWS_SECRET_ACCESS_KEY`) whose
        // mere presence in a debug log would be its own disclosure.
        let passthrough_present = {
            let base = ENV_PASSTHROUGH
                .iter()
                .filter(|key| std::env::var_os(key).is_some())
                .count();
            #[cfg(windows)]
            let windows = ENV_PASSTHROUGH_WINDOWS
                .iter()
                .filter(|key| std::env::var_os(key).is_some())
                .count();
            #[cfg(not(windows))]
            let windows = 0;
            base.saturating_add(windows)
        };
        debug!(
            passthrough_present,
            overrides = config.server_config.env.len(),
            "Effective LSP server env: allowlisted keys present, configured overrides applied"
        );

        let baseline = config.record_baseline().await;
        let mut child = ServerProcess::spawn(command)
            .map_err(|e| spawn_error(config.server_config.command.server_command().clone(), e))?;

        let stdin = child
            .take_stdin()
            .ok_or(Error::StdioCapture(StdioStream::Stdin))?;
        let stdout = child
            .take_stdout()
            .ok_or(Error::StdioCapture(StdioStream::Stdout))?;

        let stderr = child
            .take_stderr()
            .ok_or(Error::StdioCapture(StdioStream::Stderr))?;
        let stderr_capture = StderrCapture::start(stderr);

        let transport = LspTransport::with_redactions(stdin, stdout, Arc::clone(&redactions));
        let (notification_tx, notification_rx) = mpsc::channel(NOTIFICATION_CHANNEL_CAPACITY);
        let (notification_sink, publish_rx) = NotificationSink::new(notification_tx);
        let (lifecycle_tx, lifecycle_rx) = mpsc::channel(LIFECYCLE_CHANNEL_CAPACITY);
        let client = LspClient::from_transport_with_notifications(
            config.server_config.clone(),
            transport,
            notification_sink,
            lifecycle_tx,
            Arc::clone(&redactions),
            config.watch_registry_from(baseline),
        );
        #[cfg(unix)]
        let process_id = initialize_process_id(child.binding());
        #[cfg(windows)]
        let process_id = Some(mcpls_process_id());
        let (capabilities, position_encoding) =
            match Self::initialize_as(&client, &config, process_id).await {
                Ok(negotiated) => negotiated,
                Err(init_error) if is_connection_loss(&init_error) => {
                    return Err(Self::connection_loss_error(
                        &config,
                        &mut child,
                        stderr_capture,
                        &redactions,
                        init_error,
                    )
                    .await);
                }
                Err(Error::LspInitFailed { phase, cause, .. }) => {
                    // The server may be about to exit after printing its reason,
                    // so wait the (bounded) end-of-file grace whether or not it
                    // has exited yet.
                    let stderr = stderr_capture.finish(EofWait::Grace, &redactions).await;
                    let hint = Self::init_failure_hint(&config).await;
                    return Err(Error::LspInitFailed {
                        phase,
                        cause: Box::new(redactions.sanitize_error(*cause)),
                        hint,
                        stderr,
                    });
                }
                Err(init_error) => return Err(redactions.sanitize_error(init_error)),
            };

        info!("LSP server initialized successfully");

        Ok(SpawnedServer {
            server: Self {
                client,
                capabilities,
                position_encoding,
                child: Some(child),
                init_config: config,
            },
            lanes: ServerLanes {
                notifications: NotificationInbox::new(notification_rx, publish_rx),
                lifecycle: lifecycle_rx,
            },
        })
    }

    /// The error for an `initialize` that ended in a lost connection: the
    /// server exited (with its exit status) or the pipe closed first.
    async fn connection_loss_error(
        config: &ServerInitConfig,
        child: &mut ServerProcess,
        stderr_capture: StderrCapture,
        redactions: &Redactions,
        init_error: Error,
    ) -> Error {
        let exit_status = early_exit_status(child).await;
        let eof_wait = if exit_status.is_some() {
            EofWait::Grace
        } else {
            EofWait::Skip
        };
        let stderr = stderr_capture.finish(eof_wait, redactions).await;
        let hint = Self::init_failure_hint(config).await;
        match exit_status {
            Some(status) => Error::ServerExitedDuringInit {
                command: config.server_config.command.server_command().clone(),
                exit_code: status.code(),
                hint,
                stderr,
            },
            None => Error::LspInitFailed {
                phase: InitPhase::Initialize,
                cause: Box::new(redactions.sanitize_error(init_error)),
                hint,
                stderr,
            },
        }
    }

    /// The guidance for a failed `initialize` of `config`, if its cause is known.
    ///
    /// Runs on the failure path only. It walks `PATH` and reads package
    /// manifests, so it runs on the blocking pool; the hint is dropped when the
    /// pool is shutting down.
    async fn init_failure_hint(config: &ServerInitConfig) -> Option<InitFailureHint> {
        let root_uri = config.root_uri_disposition();
        let entry = config
            .trust
            .vetting()
            .map(|vetting| vetting.entry().clone());
        let config = config.clone();
        let hint = on_blocking_pool(BackgroundTask::ServerPlanning, move || {
            tsserver_pin::init_failure_hint(
                config.server_config(),
                config.workspace_roots(),
                process_env,
            )
        })
        .await;
        hint.unwrap_or_else(|error| {
            debug!(error = %ErrorChain(&error), "Dropped the init failure hint");
            None
        })
        .or_else(|| {
            entry
                .filter(|_| root_uri == RootUriDisposition::WithheldUntrusted)
                .map(|entry| InitFailureHint::RootUriWithheldUntrusted { entry })
        })
    }

    /// Logs the command and argument count at `info`, and the argument values
    /// (redacted) only at `debug`.
    fn log_spawn(server_config: &LspServerConfig, redactions: &Redactions) {
        info!(
            command = %server_config.command,
            args = server_config.args.len(),
            "spawning LSP server"
        );
        debug!(
            args = ?server_config
                .args
                .iter()
                .map(|arg| redactions.apply(arg))
                .collect::<Vec<_>>(),
            "LSP server args"
        );
        let appended = launch_defaults::appended(server_config);
        if !appended.is_empty() {
            debug!(
                options = %appended
                    .iter()
                    .map(|option| option.name().as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                "LSP server launch options appended by mcpls"
            );
        }
    }

    /// Build the child `Command` for a spawned LSP server, without spawning it.
    ///
    /// The child's environment is cleared, then [`ENV_PASSTHROUGH`] (plus
    /// `ENV_PASSTHROUGH_WINDOWS` under `cfg(windows)`) is copied in from
    /// `parent_env` for whichever of those keys it returns `Some` for, then
    /// `config.env` is applied last so it can override any passthrough
    /// value. `parent_env` is injected (production passes
    /// `std::env::var_os`) so tests can supply a fixed environment without
    /// racing on real process-global state.
    fn build_command(
        config: &LspServerConfig,
        working_dir: &ChildWorkingDir,
        parent_env: impl ParentEnv,
    ) -> Command {
        let mut command = Command::new(&config.command);
        command
            .args(&config.args)
            .args(
                launch_defaults::appended(config)
                    .iter()
                    .map(ToString::to_string),
            )
            .env_clear();
        if let ChildWorkingDir::Fixed(dir) = working_dir {
            command.current_dir(dir);
        }

        for key in ENV_PASSTHROUGH {
            if let Some(value) = child_env_var(config, key, &parent_env) {
                command.env(key, value);
            }
        }
        #[cfg(windows)]
        for key in ENV_PASSTHROUGH_WINDOWS {
            if let Some(value) = child_env_var(config, key, &parent_env) {
                command.env(key, value);
            }
        }

        command
            .envs(config.env.iter())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        command
    }

    /// Folding ranges with columns (`lineFoldingOnly: false`), the three
    /// standard kinds, and collapsed text.
    fn folding_range_capabilities() -> lsp_types::FoldingRangeClientCapabilities {
        lsp_types::FoldingRangeClientCapabilities {
            dynamic_registration: Some(false),
            line_folding_only: Some(false),
            folding_range_kind: Some(lsp_types::ClientFoldingRangeKindOptions {
                value_set: Some(vec![
                    lsp_types::FoldingRangeKind::Comment,
                    lsp_types::FoldingRangeKind::Imports,
                    lsp_types::FoldingRangeKind::Region,
                ]),
            }),
            folding_range: Some(lsp_types::ClientFoldingRangeOptions {
                collapsed_text: Some(true),
            }),
            ..Default::default()
        }
    }

    /// Code actions as `CodeAction` objects, with `data` and a resolvable `edit`.
    fn code_action_capabilities() -> lsp_types::CodeActionClientCapabilities {
        lsp_types::CodeActionClientCapabilities {
            dynamic_registration: Some(false),
            data_support: Some(true),
            resolve_support: Some(lsp_types::ClientCodeActionResolveOptions {
                properties: vec!["edit".to_string()],
            }),
            // Declare supported action kinds so the server returns
            // CodeAction objects (not just legacy Command objects).
            code_action_literal_support: Some(lsp_types::ClientCodeActionLiteralOptions {
                code_action_kind: lsp_types::ClientCodeActionKindOptions {
                    value_set: std::iter::once(lsp_types::CodeActionKind::Empty)
                        .chain(
                            crate::bridge::CodeActionKindFilter::ALL
                                .map(lsp_types::CodeActionKind::from),
                        )
                        .collect(),
                },
            }),
            ..Default::default()
        }
    }

    /// The `textDocument` half of [`Self::client_capabilities`]: one entry per
    /// request mcpls sends, since a server may gate a provider on it. Never
    /// declare `diagnostic`, which would flip servers to pull diagnostics.
    fn text_document_capabilities() -> lsp_types::TextDocumentClientCapabilities {
        lsp_types::TextDocumentClientCapabilities {
            completion: Some(lsp_types::CompletionClientCapabilities {
                dynamic_registration: Some(false),
                completion_item_kind: Some(lsp_types::ClientCompletionItemOptionsKind {
                    value_set: Some(advertised_completion_item_kinds()),
                }),
                ..Default::default()
            }),
            signature_help: Some(lsp_types::SignatureHelpClientCapabilities {
                dynamic_registration: Some(false),
                ..Default::default()
            }),
            inlay_hint: Some(lsp_types::InlayHintClientCapabilities {
                dynamic_registration: Some(false),
                ..Default::default()
            }),
            implementation: Some(lsp_types::ImplementationClientCapabilities {
                dynamic_registration: Some(false),
                link_support: Some(true),
            }),
            type_definition: Some(lsp_types::TypeDefinitionClientCapabilities {
                dynamic_registration: Some(false),
                link_support: Some(true),
            }),
            // typescript-language-server advertises `callHierarchyProvider` only when declared.
            call_hierarchy: Some(lsp_types::CallHierarchyClientCapabilities {
                dynamic_registration: Some(false),
            }),
            type_hierarchy: Some(lsp_types::TypeHierarchyClientCapabilities {
                dynamic_registration: Some(false),
            }),
            document_highlight: Some(lsp_types::DocumentHighlightClientCapabilities {
                dynamic_registration: Some(false),
            }),
            formatting: Some(lsp_types::DocumentFormattingClientCapabilities {
                dynamic_registration: Some(false),
            }),
            range_formatting: Some(lsp_types::DocumentRangeFormattingClientCapabilities {
                dynamic_registration: Some(false),
                ..Default::default()
            }),
            synchronization: Some(lsp_types::TextDocumentSyncClientCapabilities {
                dynamic_registration: Some(false),
                did_save: Some(true),
                ..Default::default()
            }),
            document_symbol: Some(lsp_types::DocumentSymbolClientCapabilities {
                dynamic_registration: Some(false),
                symbol_kind: Some(lsp_types::ClientSymbolKindOptions {
                    value_set: Some(advertised_symbol_kinds()),
                }),
                hierarchical_document_symbol_support: Some(true),
                ..Default::default()
            }),
            hover: Some(lsp_types::HoverClientCapabilities {
                dynamic_registration: Some(false),
                content_format: Some(vec![
                    lsp_types::MarkupKind::Markdown,
                    lsp_types::MarkupKind::PlainText,
                ]),
            }),
            definition: Some(lsp_types::DefinitionClientCapabilities {
                dynamic_registration: Some(false),
                link_support: Some(true),
            }),
            declaration: Some(lsp_types::DeclarationClientCapabilities {
                dynamic_registration: Some(false),
                link_support: Some(true),
            }),
            references: Some(lsp_types::ReferenceClientCapabilities {
                dynamic_registration: Some(false),
            }),
            // clangd and typescript-language-server answer `prepareProvider` only
            // when the client advertises `prepareSupport`.
            rename: Some(lsp_types::RenameClientCapabilities {
                dynamic_registration: Some(false),
                prepare_support: Some(true),
                prepare_support_default_behavior: Some(
                    lsp_types::PrepareSupportDefaultBehavior::Identifier,
                ),
                ..Default::default()
            }),
            folding_range: Some(Self::folding_range_capabilities()),
            // typescript-language-server publishes nothing unless this object is present;
            // everything the diagnostics results carry, which excludes `data`.
            publish_diagnostics: Some(Self::publish_diagnostics_capabilities()),
            selection_range: Some(lsp_types::SelectionRangeClientCapabilities {
                dynamic_registration: Some(false),
            }),
            code_action: Some(Self::code_action_capabilities()),
            ..Default::default()
        }
    }

    fn publish_diagnostics_capabilities() -> lsp_types::PublishDiagnosticsClientCapabilities {
        lsp_types::PublishDiagnosticsClientCapabilities {
            version_support: Some(true),
            diagnostics_capabilities: lsp_types::DiagnosticsCapabilities {
                related_information: Some(true),
                tag_support: Some(lsp_types::ClientDiagnosticsTagOptions {
                    value_set: vec![
                        lsp_types::DiagnosticTag::Unnecessary,
                        lsp_types::DiagnosticTag::Deprecated,
                    ],
                }),
                code_description_support: Some(true),
                ..Default::default()
            },
        }
    }

    /// Build the `capabilities` mcpls advertises in the `initialize`
    /// request, given the configured position-encoding preference order.
    ///
    /// Extracted from [`Self::initialize_as`] (S2) so a unit test can assert
    /// directly on the returned value -- in particular that
    /// `window.work_done_progress == Some(true)` (P1), without which no
    /// spec-compliant LSP server may ever initiate `$/progress` at all (see
    /// the matching `window/workDoneProgress/create` allowlist entry in
    /// [`crate::lsp::client::LspClient::server_request_result`]). Before
    /// this existed, deleting those capability lines would silently no-op
    /// the whole feature with an otherwise-green test suite.
    ///
    /// `workspace.configuration` is advertised only when `settings` are
    /// configured: without them mcpls has nothing to answer with.
    fn client_capabilities(
        position_encodings: &PositionEncodings,
        settings: Option<&LspSettings>,
    ) -> ClientCapabilities {
        ClientCapabilities {
            general: Some(GeneralClientCapabilities {
                position_encodings: Some(
                    position_encodings
                        .as_slice()
                        .iter()
                        .map(|encoding| encoding.to_kind())
                        .collect(),
                ),
                stale_request_support: Some(StaleRequestSupportOptions {
                    // mcpls does not implement active in-flight request
                    // cancellation.
                    cancel: false,
                    retry_on_content_modified: CONTENT_MODIFIED_RETRY_METHODS
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                }),
                ..Default::default()
            }),
            text_document: Some(Self::text_document_capabilities()),
            workspace: Some(lsp_types::WorkspaceClientCapabilities {
                workspace_folders: Some(true),
                configuration: settings.map(|_| true),
                file_operations: Some(lsp_types::FileOperationClientCapabilities {
                    dynamic_registration: Some(false),
                    will_rename: Some(true),
                    ..Default::default()
                }),
                // No failure handling or change annotations: edits are only described, never applied.
                workspace_edit: Some(lsp_types::WorkspaceEditClientCapabilities {
                    document_changes: Some(true),
                    resource_operations: Some(vec![
                        ResourceOperationKind::Create,
                        ResourceOperationKind::Rename,
                        ResourceOperationKind::Delete,
                    ]),
                    ..Default::default()
                }),
                symbol: Some(lsp_types::WorkspaceSymbolClientCapabilities {
                    dynamic_registration: Some(false),
                    symbol_kind: Some(lsp_types::ClientSymbolKindOptions {
                        value_set: Some(advertised_symbol_kinds()),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            // Required per LSP 3.17 before a server may send $/progress at all -- see this fn's doc.
            window: Some(lsp_types::WindowClientCapabilities {
                work_done_progress: Some(true),
                ..Default::default()
            }),
            // Required for rust-analyzer to ever emit experimental/serverStatus; other servers ignore this unrecognized key.
            experimental: Some(serde_json::json!({ "serverStatusNotification": true })),
            ..Default::default()
        }
    }

    /// [`Self::client_capabilities`] of `config`, offering file watching when
    /// the connection of `client` records registrations.
    fn connection_capabilities(
        client: &LspClient,
        config: &ServerInitConfig,
    ) -> ClientCapabilities {
        let mut capabilities = Self::client_capabilities(
            &config.position_encodings,
            config.server_config.settings.as_ref(),
        );
        if let (Some(workspace), true) = (
            capabilities.workspace.as_mut(),
            client.watch_registry().is_some(),
        ) {
            workspace.did_change_watched_files = Some(DidChangeWatchedFilesClientCapabilities {
                dynamic_registration: Some(true),
                relative_pattern_support: Some(true),
            });
        }
        capabilities
    }

    /// [`Self::initialize_as`] with this process as the parent.
    #[cfg(test)]
    async fn initialize(
        client: &LspClient,
        config: &ServerInitConfig,
    ) -> Result<(ServerCapabilities, PositionEncodingKind)> {
        Self::initialize_as(client, config, Some(mcpls_process_id())).await
    }

    /// Perform LSP initialization handshake.
    ///
    /// Sends initialize request and waits for response, then sends the
    /// initialized and `workspace/didChangeConfiguration` notifications.
    ///
    /// The pushed settings are the configured per-server settings. Without
    /// any they are null rather than `{}`: some servers rebuild their
    /// preferences from an empty settings map and so drop their
    /// `initialization_options`, while a non-map value is ignored. Because
    /// configured settings are never empty (see [`LspSettings`]), servers
    /// such as jdtls may replace their `initialization_options`-derived
    /// preferences with them.
    ///
    /// `process_id` is the parent process
    /// the server may watch (`None` is allowed by LSP and sent while a
    /// lifeline watchdog is bound: a server that exits when mcpls vanishes
    /// would otherwise race the watchdog's freeze of its descendants).
    async fn initialize_as(
        client: &LspClient,
        config: &ServerInitConfig,
        process_id: Option<i32>,
    ) -> Result<(ServerCapabilities, PositionEncodingKind)> {
        debug!("Sending initialize request");
        if config.server_config().initialization_options.is_some()
            && config.server_config().settings.is_some()
        {
            warn!(
                server = %config.server_config.command,
                "server has both initialization_options and settings: servers that pull \
                 workspace/configuration (rust-analyzer, jdtls) may replace the options with \
                 the settings"
            );
        }

        let workspace_folders: Vec<WorkspaceFolder> = config
            .folders()
            .canonical()
            .iter()
            .map(|root| workspace_folder(root))
            .collect::<Result<Vec<_>>>()?;

        let capabilities = Self::connection_capabilities(client, config);
        let root_uri = match config.root_uri_disposition() {
            RootUriDisposition::Sent => workspace_folders.first().map(|folder| folder.uri.clone()),
            RootUriDisposition::Withheld | RootUriDisposition::WithheldUntrusted => None,
        };
        let folder_count = workspace_folders.len();

        let params = InitializeParams {
            process_id,
            #[expect(
                deprecated,
                reason = "servers without workspace folder support, such as phpactor, only read `root_uri`"
            )]
            root_uri,
            initialization_options: config
                .server_config()
                .initialization_options
                .clone()
                .map(InitializationOptions::into_value),
            capabilities,
            client_info: Some(ClientInfo {
                name: "mcpls".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
            workspace_folders_initialize_params: lsp_types::WorkspaceFoldersInitializeParams {
                workspace_folders: Some(lsp_types::WorkspaceFolders::WorkspaceFolderList(
                    workspace_folders,
                )),
            },
            ..Default::default()
        };

        // Use the server's configured timeout for the initialize handshake too,
        // not a hardcoded 30s: large solutions (e.g. a 130-project Unity .sln via
        // OmniSharp) take minutes to respond to `initialize`.
        let result: InitializeResult = client
            .request_typed::<InitializeRequest>(
                params,
                config.server_config.timeout_seconds.as_duration(),
            )
            .await
            .map_err(|e| {
                if is_connection_loss(&e) {
                    e
                } else {
                    Error::LspInitFailed {
                        phase: InitPhase::Initialize,
                        cause: Box::new(e),
                        hint: None,
                        stderr: None,
                    }
                }
            })?;

        client.set_references_quirk(ReferencesQuirk::from_server_info(
            result.server_info.as_ref(),
        ));

        Self::warn_if_later_roots_unserved(config, &result.capabilities, folder_count);

        let position_encoding = result
            .capabilities
            .position_encoding
            .clone()
            .unwrap_or(PositionEncodingKind::UTF16);

        debug!(
            encoding = ?position_encoding,
            "Server capabilities received"
        );

        notify_handshake::<InitializedNotification>(
            client,
            InitPhase::Initialized,
            InitializedParams {},
        )
        .await?;
        client.load_window().mark_initialized();
        notify_handshake::<DidChangeConfigurationNotification>(
            client,
            InitPhase::DidChangeConfiguration,
            DidChangeConfigurationParams {
                settings: config
                    .server_config
                    .settings
                    .as_ref()
                    .map_or(serde_json::Value::Null, LspSettings::to_value),
            },
        )
        .await?;

        Ok((result.capabilities, position_encoding))
    }

    /// Warns when the server is rooted at the first workspace root only: it
    /// got `rootUri` and reports no workspace folder support, so a project in
    /// a later root may give empty results (#1133).
    fn warn_if_later_roots_unserved(
        config: &ServerInitConfig,
        capabilities: &ServerCapabilities,
        folder_count: usize,
    ) {
        let supports_folders = capabilities
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.workspace_folders.as_ref())
            .and_then(|folders| folders.supported)
            .unwrap_or(false);
        // These serve every root without advertising folder support.
        let command = config.server_config.command.as_str();
        let serves_every_root = [
            BuiltinServer::Clangd,
            BuiltinServer::TypescriptLanguageServer,
        ]
        .iter()
        .any(|builtin| builtin.matches_command(command));
        if folder_count > 1
            && !supports_folders
            && !serves_every_root
            && config.server_config.root_uri != RootUri::PerRoot
            && config.root_uri_disposition() == RootUriDisposition::Sent
        {
            warn!(
                server = %config.server_config.id(),
                workspace_roots = folder_count,
                "server reports no workspace folder support, so it may serve only the first \
                 workspace root and return empty results for the others; set \
                 root_uri = \"per_root\" on its entry to run one server per root"
            );
        }
    }

    /// Get server capabilities.
    #[must_use]
    pub const fn capabilities(&self) -> &ServerCapabilities {
        &self.capabilities
    }

    /// Get negotiated position encoding.
    #[must_use]
    pub fn position_encoding(&self) -> PositionEncodingKind {
        self.position_encoding.clone()
    }

    /// Get client for making requests.
    #[must_use]
    pub const fn client(&self) -> &LspClient {
        &self.client
    }

    /// Non-blocking check for whether the child process has already exited.
    ///
    /// Uses [`tokio::process::Child::try_wait`] on the leader process, which never blocks waiting
    /// for the process: `true` means it is gone (crashed, killed, or exited
    /// on its own), and any [`LspClient`] obtained from [`Self::client`] is
    /// now permanently disconnected -- new requests through it fail with
    /// [`crate::error::Error::ServerTerminated`]. Callers that want to
    /// recover substitute a freshly [`Self::spawn`]ed replacement.
    ///
    /// Always returns `Ok(false)` for a test fixture with no real backing
    /// process (`self.child` is `None`) -- there is nothing to have exited.
    /// [`Self::spawn`] always populates `child`, so production code never
    /// observes this case.
    ///
    /// # Errors
    ///
    /// Returns an error if the OS fails to report the process's status.
    pub fn has_exited(&mut self) -> Result<bool> {
        match &mut self.child {
            Some(child) => Ok(child.try_wait()?.is_some()),
            None => Ok(false),
        }
    }

    /// Whether this server can no longer serve requests: its child process
    /// has exited, or its message loop has stopped (e.g. it panicked) while
    /// the child is still running.
    ///
    /// Unlike [`Self::has_exited`], this catches a live child whose connection
    /// is already dead, which nothing else would ever respawn. Test fixtures
    /// with no child process are never reported dead.
    ///
    /// # Errors
    ///
    /// Returns an error if the OS fails to report the process's status.
    pub(crate) fn is_dead(&mut self) -> Result<bool> {
        if self.has_exited()? {
            return Ok(true);
        }
        Ok(self.child.is_some() && self.client.is_message_loop_finished())
    }

    /// Shutdown server gracefully, with an overall deadline of [`SHUTDOWN_TIMEOUT`].
    ///
    /// Sends the LSP `shutdown` request, waits for the response, has the
    /// lifeline watchdog freeze and record descendants that escaped the
    /// server's process group (Unix), sends the `exit` notification, stops the
    /// message loop, then waits up to a grace period (never past the overall
    /// deadline) for the leader process to exit on its own. Whatever is left,
    /// including escapees that left the group through `setsid`/`setpgid` and
    /// shared daemons such as Gradle or Bloop, is then killed and waited for,
    /// up to [`crate::lsp::LIFELINE_SWEEP_BUDGET`] beyond the deadline, so
    /// when this returns the server's whole tree is gone. If the escapee mark
    /// fails the `exit` notification is skipped and the tree is killed right
    /// away. A test fixture with no real backing process skips the process
    /// steps.
    ///
    /// # Errors
    ///
    /// Returns the first error of the handshake or the message-loop stop,
    /// including [`Error::ShutdownTimeout`] when the deadline elapsed. The
    /// process tree is still torn down regardless of whether this returns
    /// `Ok` or `Err`.
    pub async fn shutdown(mut self) -> Result<()> {
        self.terminate(SHUTDOWN_TIMEOUT, ExitGrace::WithinBudget)
            .await
    }

    /// Stop the server and its whole process tree, leaving `self` usable as a
    /// dead server (`is_dead()` is `true` for a real process).
    ///
    /// Sends the LSP `shutdown` request, waits for the response, sends the
    /// `exit` notification and stops the message loop, all within `budget`.
    /// It then lets the leader process exit on its own for as long as `grace`
    /// allows, which is the only path that lets the server reap its own
    /// children. Whatever is left in the server's process group is then killed
    /// (on Unix this includes shared daemons such as Gradle or Bloop started
    /// by the server). A test fixture with no real backing process (`child`
    /// is `None`) skips the process steps.
    ///
    /// # Errors
    ///
    /// Returns the first error of the handshake or the message-loop stop,
    /// including [`Error::ShutdownTimeout`] when `budget` elapsed. The
    /// process tree is still torn down regardless of whether this returns
    /// `Ok` or `Err`.
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "SHUTDOWN_TIMEOUT and CHILD_EXIT_GRACE are small constants"
    )]
    pub(crate) async fn terminate(&mut self, budget: Duration, grace: ExitGrace) -> Result<()> {
        debug!("Shutting down LSP server");

        let deadline = Instant::now() + budget;
        let client = &mut self.client;
        let shutdown_request_timeout = Duration::from_secs(5).min(budget);

        let handshake: Result<Handshake> = timeout_at(deadline, async {
            client.suppress_cancels();
            let _: serde_json::Value = client
                .request(
                    ShutdownRequest::METHOD.as_str(),
                    (),
                    shutdown_request_timeout,
                )
                .await?;
            #[cfg(unix)]
            if let Some(child) = self.child.as_mut()
                && let MarkOutcome::Failed(failure) = child.mark_escapees().await
            {
                return Ok(Handshake::ExitWithheld(failure));
            }
            client.notify_typed::<ExitNotification>(()).await?;
            Ok(Handshake::ExitSent)
        })
        .await
        .unwrap_or(Err(Error::ShutdownTimeout));
        let outcome = handshake
            .as_ref()
            .map_or(Handshake::Failed, |outcome| *outcome);
        let handshake = handshake.map(drop);
        let handshake = match client.shutdown_until(deadline).await {
            Ok(()) => handshake,
            Err(e) => handshake.and(Err(e)),
        };

        if let Some(child) = &mut self.child {
            let wait = child_exit_wait(
                grace,
                outcome,
                &handshake,
                deadline.saturating_duration_since(Instant::now()),
            );
            match timeout(wait, child.wait()).await {
                Ok(Ok(status)) if outcome == Handshake::ExitSent => {
                    debug!(
                        ?status,
                        "LSP server process exited after `exit` notification"
                    );
                }
                Ok(Ok(status)) => {
                    debug!(
                        ?status,
                        "LSP server process exited without an `exit` notification"
                    );
                }
                Ok(Err(e)) => warn!(error = %e, "failed to wait for LSP server process exit"),
                Err(_) if outcome == Handshake::ExitSent => warn!(
                    waited = ?wait,
                    "LSP server process did not exit within the wait after `exit` \
                     notification, killing it"
                ),
                Err(_) => warn!(
                    waited = ?wait,
                    ?outcome,
                    "LSP server process killed without an `exit` notification"
                ),
            }
            let sweep_budget = deadline
                .saturating_duration_since(Instant::now())
                .clamp(MIN_SWEEP_BUDGET, crate::lsp::LIFELINE_SWEEP_BUDGET);
            child.terminate_tree(sweep_budget).await;
        }

        handshake?;
        info!("LSP server shut down successfully");
        Ok(())
    }

    /// Spawns and initializes one server, turning an error or a panic into
    /// that server's [`ServerStartOutcome::Failed`] so it can never affect a
    /// sibling. Logs the outcome with the id and elapsed time.
    ///
    /// Runs on the caller's task: dropping the future drops the child
    /// process it owns.
    pub(crate) async fn start_contained(config: &ServerInitConfig) -> ServerStartOutcome {
        Box::pin(contain(config, Self::spawn(config.clone()))).await
    }
}

/// Drives `start` (one server's spawn and handshake) and classifies how it
/// ended; see [`LspServer::start_contained`].
async fn contain(
    config: &ServerInitConfig,
    start: impl std::future::Future<Output = Result<SpawnedServer>>,
) -> ServerStartOutcome {
    let server_id = config.server_config.id();
    let language_id = config.server_config.language_id.clone();
    let command = config.server_config.command.server_command().clone();
    let started = Instant::now();

    let reason = match crate::util::catch_panic(start).await {
        Ok(Ok(spawned)) => {
            info!(
                %server_id,
                %command,
                elapsed = ?started.elapsed(),
                "Successfully spawned LSP server"
            );
            return ServerStartOutcome::Started(Box::new(spawned));
        }
        Ok(Err(e)) => {
            tracing::error!(
                %server_id,
                %command,
                elapsed = ?started.elapsed(),
                error = %e,
                "Failed to spawn LSP server"
            );
            StartupFailure::Spawn(Arc::new(e))
        }
        Err(panicked) => {
            tracing::error!(
                %server_id,
                %command,
                elapsed = ?started.elapsed(),
                panic = %panicked.message(),
                "Starting LSP server panicked"
            );
            StartupFailure::InitTaskPanicked
        }
    };
    ServerStartOutcome::Failed(ServerSpawnFailure {
        server_id,
        language_id,
        command,
        reason,
    })
}

fn mcpls_process_id() -> i32 {
    i32::try_from(std::process::id()).unwrap_or(i32::MAX)
}

/// The `processId` to send: none while a lifeline watchdog is bound, the real
/// mcpls pid otherwise.
#[cfg(unix)]
fn initialize_process_id(binding: Binding) -> Option<i32> {
    match binding {
        Binding::Bound => None,
        Binding::Unbound => Some(mcpls_process_id()),
    }
}

/// Sends one handshake notification, mapping a failed write to
/// [`Error::LspInitFailed`] naming the notification's method.
async fn notify_handshake<N>(client: &LspClient, phase: InitPhase, params: N::Params) -> Result<()>
where
    N: lsp_types::Notification,
{
    client
        .notify_typed::<N>(params)
        .await
        .map_err(|e| Error::LspInitFailed {
            phase,
            cause: Box::new(e),
            hint: None,
            stderr: None,
        })
}

/// How a server treats `textDocument/references` with the declaration
/// excluded, decided once from the name it reports at `initialize`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReferencesQuirk {
    /// Excludes only the declaration.
    #[default]
    Standard,
    /// Also excludes imports, re-exports and implementing members as if they
    /// were declarations (the native TypeScript server, #973).
    DeclarationsAsReferences,
}

impl ReferencesQuirk {
    /// The names the native TypeScript server reports: `typescript-go` up to
    /// 7.0, `typescript` since 7.1 (#1163).
    const NATIVE_TYPESCRIPT: [&str; 2] = ["typescript-go", "typescript"];

    fn from_server_info(info: Option<&lsp_types::ServerInfo>) -> Self {
        match info {
            Some(info) if Self::NATIVE_TYPESCRIPT.contains(&info.name.as_str()) => {
                Self::DeclarationsAsReferences
            }
            _ => Self::Standard,
        }
    }
}

/// Whether `error` means the connection to the server is gone, as opposed to
/// the server answering with a failure of its own.
const fn is_connection_loss(error: &Error) -> bool {
    matches!(
        error,
        Error::ServerTerminated
            | Error::TaskFailed {
                task: BackgroundTask::LspReceiver,
                ..
            }
    )
}

/// Exit status of `child` if it has exited (or does so within
/// [`EARLY_EXIT_PROBE`]), `None` if it is still running.
async fn early_exit_status(child: &mut ServerProcess) -> Option<std::process::ExitStatus> {
    timeout(EARLY_EXIT_PROBE, child.wait()).await.ok()?.ok()
}

/// Classify a spawn failure: a missing executable gets its own variant so the
/// message can carry PATH and install guidance.
fn spawn_error(command: ServerCommand, source: std::io::Error) -> Error {
    if source.kind() == std::io::ErrorKind::NotFound {
        Error::ServerNotFound {
            command,
            io: source,
        }
    } else {
        Error::ServerSpawnFailed { command, source }
    }
}

/// The process environment as `(name, value)` pairs, skipping non-UTF-8 entries.
pub fn current_environment() -> Vec<(String, String)> {
    std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

/// Build the `workspace/workspaceFolders` entry for one configured root.
///
/// Reserved characters have to be percent-encoded here: an unencoded `#`
/// would truncate the path into a URI fragment, and `[` / `]` are rejected
/// outright by `Uri`.
fn workspace_folder(root: &Path) -> Result<WorkspaceFolder> {
    let uri = try_path_to_uri(root).ok_or_else(|| Error::PathToUri(root.to_path_buf()))?;
    Ok(WorkspaceFolder {
        uri,
        name: root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("workspace")
            .to_string(),
    })
}

/// Builds an `LspServer` that can be registered without a real language
/// server: an inert, in-memory transport (see `crate::test_lsp`) and no
/// backing child process (`child: None`) -- neither is ever read from or
/// written to.
///
/// `pub` rather than private to this module's own `tests` (`lifecycle` is a
/// private module, so this stays crate-scoped in practice, per the
/// `redundant_pub_crate` clippy lint): it constructs `LspServer` via a
/// struct literal, which only code inside this module can do (all its
/// fields are private), so this is the one place other modules'
/// shutdown-path tests (`bridge::translator`, `lib.rs`) can get a real,
/// registerable `LspServer` from.
#[cfg(test)]
pub fn fake_lsp_server() -> LspServer {
    fake_lsp_server_with_config(LspServerConfig::pyright())
}

/// As [`fake_lsp_server`], with a caller-chosen config, which is also what
/// the returned server reports as its `init_config`.
#[cfg(test)]
pub fn fake_lsp_server_with_config(server_config: LspServerConfig) -> LspServer {
    let transport = crate::test_lsp::inert_transport();
    let client = LspClient::from_transport(server_config.clone(), transport);
    LspServer {
        client,
        capabilities: lsp_types::ServerCapabilities::default(),
        position_encoding: PositionEncodingKind::UTF8,
        child: None,
        init_config: crate::test_lsp::init_config_for(server_config),
    }
}

/// [`fake_lsp_server_with_config`] with inert lanes, as [`LspServer::spawn`]
/// returns it.
#[cfg(test)]
pub fn fake_spawned_server_with_config(server_config: LspServerConfig) -> SpawnedServer {
    let (_, messages) = mpsc::channel(1);
    let (_, lifecycle) = mpsc::channel(1);
    SpawnedServer {
        server: fake_lsp_server_with_config(server_config),
        lanes: ServerLanes {
            notifications: NotificationInbox::new(messages, crate::lsp::PublishReader::closed()),
            lifecycle,
        },
    }
}

/// A server whose child process (`sleep`) is alive but whose message loop
/// dies at once on its inert transport -- the shape of a panicked loop.
#[cfg(test)]
#[cfg(unix)]
pub fn fake_lsp_server_with_dead_loop_and_live_child() -> LspServer {
    let child = tokio::process::Command::new("sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .unwrap_or_else(|e| panic!("failed to spawn sleep: {e}"));
    let mut server = fake_lsp_server();
    server.child = Some(ServerProcess::from_unbound(child));
    server
}

#[cfg(test)]
impl LspServer {
    /// Construct an `LspServer` fixture carrying the given capabilities, for
    /// tests elsewhere in the crate that need to drive capability-gated
    /// dispatch paths in `Translator` without spawning a real language server.
    ///
    /// The underlying client and child process (`child: None`) are inert
    /// placeholders — only `capabilities()` is meaningful on the returned
    /// value.
    ///
    /// Uses `LspClient::new` (uninitialized, no background task) rather than
    /// `LspClient::from_transport`, so this does not depend on the Tokio
    /// message loop or a real process at all.
    pub(crate) fn new_for_test(capabilities: ServerCapabilities) -> Self {
        Self::new_for_test_with_encoding(capabilities, PositionEncodingKind::UTF16)
    }

    /// As [`Self::new_for_test`], but with a caller-chosen negotiated
    /// encoding -- for tests exercising a non-UTF-16 conversion path (e.g.
    /// `EncodingCtx`-driven range conversion) without spawning a real
    /// process.
    pub(crate) fn new_for_test_with_encoding(
        capabilities: ServerCapabilities,
        position_encoding: PositionEncodingKind,
    ) -> Self {
        Self::new_for_test_with_client(
            capabilities,
            position_encoding,
            LspClient::new(LspServerConfig::rust_analyzer()),
        )
    }

    /// As [`Self::new_for_test_with_encoding`], but around a caller-built
    /// client -- for tests that drive the client over a scripted transport
    /// (see `crate::test_lsp`).
    pub(crate) fn new_for_test_with_client(
        capabilities: ServerCapabilities,
        position_encoding: PositionEncodingKind,
        client: LspClient,
    ) -> Self {
        Self {
            client,
            capabilities,
            position_encoding,
            child: None,
            init_config: crate::test_lsp::init_config_for(LspServerConfig::rust_analyzer()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use std::collections::HashMap;

    use super::*;
    use crate::bridge::{Capability, DiagnosticsRole, PositionEncoding};
    use crate::config::{FilePattern, HostOs, LanguageId, TimeoutSecs, ToolSet};
    use crate::lsp::JsonRpcError;

    #[test]
    fn test_child_exit_wait_follows_the_grace_policy() {
        let remaining = Duration::from_secs(10);
        let grace = Duration::from_secs(7);
        let answered = Ok(());
        let unanswered = Err(Error::ShutdownTimeout);
        let wait = |policy, handshake, answered: &Result<()>| {
            child_exit_wait(policy, handshake, answered, remaining)
        };

        assert_eq!(
            wait(ExitGrace::WithinBudget, Handshake::ExitSent, &answered),
            CHILD_EXIT_GRACE
        );
        assert_eq!(
            child_exit_wait(
                ExitGrace::WithinBudget,
                Handshake::ExitSent,
                &answered,
                Duration::from_secs(1)
            ),
            Duration::from_secs(1)
        );
        assert_eq!(
            wait(ExitGrace::IfAnswered(grace), Handshake::ExitSent, &answered),
            grace
        );
        assert_eq!(
            wait(
                ExitGrace::IfAnswered(grace),
                Handshake::ExitSent,
                &unanswered
            ),
            Duration::ZERO
        );
    }

    #[test]
    fn test_child_exit_wait_is_skipped_only_when_exit_is_withheld() {
        let wait = |handshake| {
            child_exit_wait(
                ExitGrace::WithinBudget,
                handshake,
                &Ok(()),
                Duration::from_secs(10),
            )
        };
        assert_eq!(wait(Handshake::ExitSent), CHILD_EXIT_GRACE);
        assert_eq!(wait(Handshake::Failed), CHILD_EXIT_GRACE);
        #[cfg(unix)]
        assert_eq!(
            wait(Handshake::ExitWithheld(MarkFailure::NoConfirmation)),
            Duration::ZERO
        );
    }

    /// Without a watcher, as in `doctor`, nothing records registrations, so
    /// no file watching is offered.
    #[test]
    fn test_a_connection_without_a_watch_signal_records_no_registrations() {
        let config = ServerInitConfig::new(
            LspServerConfig::pyright(),
            WorkspaceRoots::default(),
            PositionEncodings::DEFAULT,
            Arc::default(),
        );

        assert!(config.watch_registry_from(None).is_none());
        let wired = config.with_watch_signal(WatchSignal::default());
        let supported = cfg!(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "windows"
        ));
        assert_eq!(wired.watch_registry_from(None).is_some(), supported);
    }

    mod baseline_recording {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use super::*;
        use crate::config::ClientFileWatching;
        use crate::lsp::watch_baseline::BaselineProbe;

        fn watched_config(probe: BaselineProbe) -> ServerInitConfig {
            ServerInitConfig::new(
                LspServerConfig::pyright(),
                WorkspaceRoots::default(),
                PositionEncodings::DEFAULT,
                Arc::default(),
            )
            .with_watch_signal(WatchSignal::default())
            .with_baseline(BaselineSetup::new(probe))
        }

        macro_rules! counting_probe {
            ($calls:ident) => {
                static $calls: AtomicUsize = AtomicUsize::new(0);

                fn probe(_: &WorkspaceRoots) -> Option<WatchBaseline> {
                    $calls.fetch_add(1, Ordering::SeqCst);
                    Some(WatchBaseline::default())
                }
            };
        }

        #[tokio::test]
        async fn test_first_start_walks() {
            counting_probe!(CALLS);
            let config = watched_config(probe);

            assert!(config.record_baseline().await.is_none());
            assert_eq!(CALLS.load(Ordering::SeqCst), usize::from(cfg!(unix)));
        }

        #[tokio::test]
        async fn test_nothing_is_walked_without_a_watch_signal() {
            counting_probe!(CALLS);
            let mut config = watched_config(probe);
            config.watch_signal = None;

            assert!(config.record_baseline().await.is_none());
            assert_eq!(CALLS.load(Ordering::SeqCst), 0);
        }

        #[tokio::test]
        async fn test_nothing_is_walked_when_file_watching_is_off() {
            counting_probe!(CALLS);
            let mut config = watched_config(probe);
            config.server_config.client_file_watching = Some(ClientFileWatching::Disabled);

            assert!(config.record_baseline().await.is_none());
            assert_eq!(CALLS.load(Ordering::SeqCst), 0);
        }

        #[tokio::test]
        async fn test_respawn_after_a_registering_connection_walks() {
            counting_probe!(CALLS);
            let config = watched_config(probe);
            let history = config.baseline.as_ref().unwrap().history().clone();
            history.record().store(true, Ordering::SeqCst);

            config.record_baseline().await;
            assert_eq!(CALLS.load(Ordering::SeqCst), usize::from(cfg!(unix)));
        }

        #[tokio::test]
        async fn test_respawn_after_a_never_registered_dropped_connection_does_not_walk() {
            counting_probe!(CALLS);
            let config = watched_config(probe);
            let registry = config.watch_registry_from(None);
            drop(registry);

            config.record_baseline().await;
            assert_eq!(CALLS.load(Ordering::SeqCst), 0);
        }

        #[tokio::test]
        async fn test_a_workspace_over_the_bounds_is_not_probed_again() {
            static CALLS: AtomicUsize = AtomicUsize::new(0);

            fn probe(_: &WorkspaceRoots) -> Option<WatchBaseline> {
                CALLS.fetch_add(1, Ordering::SeqCst);
                None
            }
            let config = watched_config(probe);

            assert!(config.record_baseline().await.is_none());
            assert!(config.record_baseline().await.is_none());
            assert_eq!(CALLS.load(Ordering::SeqCst), usize::from(cfg!(unix)));
        }

        #[cfg(unix)]
        #[tokio::test(start_paused = true)]
        async fn test_a_probe_stuck_past_the_deadline_gives_a_spawn_without_baseline() {
            static RELEASE: AtomicUsize = AtomicUsize::new(0);
            static CALLS: AtomicUsize = AtomicUsize::new(0);

            #[expect(clippy::unnecessary_wraps, reason = "the signature of a BaselineProbe")]
            fn probe(_: &WorkspaceRoots) -> Option<WatchBaseline> {
                CALLS.fetch_add(1, Ordering::SeqCst);
                // Bounded so that a failing test ends instead of hanging.
                for _ in 0..2_000 {
                    if RELEASE.load(Ordering::SeqCst) != 0 {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Some(WatchBaseline::default())
            }
            let config = watched_config(probe);

            // A running blocking task stops the paused clock from advancing itself.
            let (recorded, ()) = tokio::join!(config.record_baseline(), async {
                // The probe's thread starts in real time, so wait for it first.
                let begun = std::time::Instant::now();
                while CALLS.load(Ordering::SeqCst) == 0 && begun.elapsed() < BASELINE_DEADLINE {
                    tokio::task::yield_now().await;
                }
                tokio::time::advance(BASELINE_DEADLINE + Duration::from_millis(1)).await;
            });
            assert!(recorded.is_none());
            assert_eq!(RELEASE.swap(1, Ordering::SeqCst), 0);
            assert!(config.record_baseline().await.is_none());
            assert_eq!(CALLS.load(Ordering::SeqCst), 1);
        }

        #[tokio::test]
        async fn test_an_empty_baseline_is_not_kept() {
            counting_probe!(CALLS);
            let config = watched_config(probe);

            assert!(config.record_baseline().await.is_none());
            assert!(
                config
                    .watch_registry_from(None)
                    .is_none_or(|registry| registry.baseline().is_none())
            );
        }
    }

    #[test]
    fn test_client_capabilities_offer_configured_encodings_in_order() {
        let encodings =
            PositionEncodings::new(vec![PositionEncoding::Utf32, PositionEncoding::Utf8]).unwrap();
        let general = LspServer::client_capabilities(&encodings, None)
            .general
            .unwrap();
        assert_eq!(
            general.position_encodings,
            Some(vec![
                PositionEncodingKind::UTF32,
                PositionEncodingKind::UTF8
            ])
        );
    }

    /// P1/S2: without `window.work_done_progress == Some(true)`, no
    /// spec-compliant LSP server may ever initiate `$/progress` at all.
    /// Regression guard: deleting the capability lines in
    /// `client_capabilities` must fail this test, not silently no-op the
    /// whole feature with an otherwise-green suite.
    #[test]
    fn test_client_capabilities_advertises_work_done_progress() {
        let capabilities = LspServer::client_capabilities(&PositionEncodings::DEFAULT, None);

        assert_eq!(
            capabilities.window.and_then(|w| w.work_done_progress),
            Some(true)
        );
    }

    /// Without `prepareSupport`, clangd and typescript-language-server never
    /// advertise `prepareProvider`, which would make `prepare_rename`
    /// unreachable on them.
    #[test]
    fn test_client_capabilities_advertises_prepare_rename_support() {
        let rename = LspServer::client_capabilities(&PositionEncodings::DEFAULT, None)
            .text_document
            .and_then(|t| t.rename)
            .unwrap();

        assert_eq!(rename.prepare_support, Some(true));
        assert_eq!(
            rename.prepare_support_default_behavior,
            Some(lsp_types::PrepareSupportDefaultBehavior::Identifier)
        );
    }

    #[test]
    fn test_client_capabilities_advertises_folding_range_with_columns_and_collapsed_text() {
        let folding = LspServer::client_capabilities(&PositionEncodings::DEFAULT, None)
            .text_document
            .and_then(|t| t.folding_range)
            .unwrap();

        assert_eq!(folding.line_folding_only, Some(false));
        assert_eq!(
            folding
                .folding_range
                .and_then(|options| options.collapsed_text),
            Some(true)
        );
    }

    #[test]
    fn test_client_capabilities_advertises_selection_range() {
        let capabilities = LspServer::client_capabilities(&PositionEncodings::DEFAULT, None)
            .text_document
            .and_then(|t| t.selection_range)
            .unwrap();

        assert_eq!(capabilities.dynamic_registration, Some(false));
    }

    #[test]
    fn test_client_capabilities_advertise_did_save_without_dynamic_registration() {
        let synchronization = LspServer::client_capabilities(&PositionEncodings::DEFAULT, None)
            .text_document
            .and_then(|t| t.synchronization)
            .unwrap();

        assert_eq!(
            synchronization,
            lsp_types::TextDocumentSyncClientCapabilities {
                dynamic_registration: Some(false),
                did_save: Some(true),
                ..Default::default()
            }
        );
    }

    #[test]
    fn test_client_capabilities_advertises_what_the_diagnostic_results_carry() {
        let capabilities = LspServer::client_capabilities(&PositionEncodings::DEFAULT, None)
            .text_document
            .and_then(|t| t.publish_diagnostics)
            .unwrap();

        assert_eq!(
            serde_json::to_value(capabilities).unwrap(),
            serde_json::json!({
                "versionSupport": true,
                "relatedInformation": true,
                "tagSupport": {"valueSet": [1, 2]},
                "codeDescriptionSupport": true,
            })
        );
    }

    /// Exhaustive on purpose: a new [`Capability`] does not compile until the
    /// client capability of its request is named here.
    #[test]
    fn test_client_capabilities_declare_the_request_of_every_capability() {
        let capabilities = LspServer::client_capabilities(&PositionEncodings::DEFAULT, None);
        let text = capabilities.text_document.unwrap();
        let workspace = capabilities.workspace.unwrap();
        let symbol = workspace.symbol;
        let file_operations = workspace.file_operations.unwrap();

        for capability in Capability::ALL {
            let declared = match capability {
                Capability::Completions => text.completion.is_some(),
                Capability::SignatureHelp => text.signature_help.is_some(),
                Capability::InlayHints => text.inlay_hint.is_some(),
                Capability::Hover => text.hover.is_some(),
                Capability::Definition => text.definition.is_some(),
                Capability::References => text.references.is_some(),
                Capability::Implementation => text.implementation.is_some(),
                Capability::TypeDefinition => text.type_definition.is_some(),
                Capability::CallHierarchy => text.call_hierarchy.is_some(),
                Capability::Rename => text.rename.is_some(),
                Capability::FormatDocument => text.formatting.is_some(),
                Capability::CodeActions => text.code_action.is_some(),
                Capability::DocumentSymbols => text.document_symbol.is_some(),
                Capability::WorkspaceSymbols => symbol.is_some(),
                Capability::Declaration => text.declaration.is_some(),
                Capability::TypeHierarchy => text.type_hierarchy.is_some(),
                Capability::PrepareRename => text
                    .rename
                    .as_ref()
                    .is_some_and(|rename| rename.prepare_support == Some(true)),
                Capability::DocumentHighlights => text.document_highlight.is_some(),
                Capability::FormatRange => text.range_formatting.is_some(),
                Capability::SelectionRange => text.selection_range.is_some(),
                Capability::FoldingRange => text.folding_range.is_some(),
                Capability::WillRenameFiles => file_operations.will_rename == Some(true),
            };
            assert!(declared, "{capability:?}");
        }
    }

    #[test]
    fn test_client_capabilities_declare_every_symbol_and_completion_item_kind() {
        let capabilities = LspServer::client_capabilities(&PositionEncodings::DEFAULT, None);

        let symbol_kinds = capabilities
            .workspace
            .and_then(|w| w.symbol)
            .and_then(|s| s.symbol_kind)
            .and_then(|k| k.value_set);
        assert_eq!(symbol_kinds, Some(advertised_symbol_kinds()));
        let item_kinds = capabilities
            .text_document
            .and_then(|t| t.completion)
            .and_then(|c| c.completion_item_kind)
            .and_then(|k| k.value_set)
            .unwrap();
        assert_eq!(item_kinds.len(), 25);
        assert!(
            !item_kinds
                .iter()
                .any(|kind| matches!(kind, CompletionItemKind::Custom(_)))
        );
    }

    #[test]
    fn test_client_capabilities_declare_document_changes_and_file_operations() {
        let edit = LspServer::client_capabilities(&PositionEncodings::DEFAULT, None)
            .workspace
            .and_then(|w| w.workspace_edit)
            .unwrap();

        assert_eq!(edit.document_changes, Some(true));
        assert_eq!(
            edit.resource_operations,
            Some(vec![
                ResourceOperationKind::Create,
                ResourceOperationKind::Rename,
                ResourceOperationKind::Delete,
            ])
        );
    }

    fn expected_text_document_capabilities() -> serde_json::Value {
        let unregistered = serde_json::json!({ "dynamicRegistration": false });
        let linked = serde_json::json!({ "dynamicRegistration": false, "linkSupport": true });
        let symbol_kinds: Vec<u32> = (1..=26).collect();
        let completion_item_kinds: Vec<u32> = (1..=25).collect();
        serde_json::json!({
        "synchronization": { "dynamicRegistration": false, "didSave": true },
        "completion": {
            "dynamicRegistration": false,
            "completionItemKind": { "valueSet": completion_item_kinds },
        },
        "hover": {
            "dynamicRegistration": false,
            "contentFormat": ["markdown", "plaintext"],
        },
        "signatureHelp": unregistered,
        "declaration": linked,
        "definition": linked,
        "typeDefinition": linked,
        "implementation": linked,
        "references": unregistered,
        "documentHighlight": unregistered,
        "documentSymbol": {
            "dynamicRegistration": false,
            "symbolKind": { "valueSet": symbol_kinds },
            "hierarchicalDocumentSymbolSupport": true,
        },
        "codeAction": {
            "dynamicRegistration": false,
            "dataSupport": true,
            "resolveSupport": { "properties": ["edit"] },
            "codeActionLiteralSupport": {
                "codeActionKind": { "valueSet": [
                    "",
                    "quickfix",
                    "refactor",
                    "refactor.extract",
                    "refactor.inline",
                    "refactor.move",
                    "refactor.rewrite",
                    "source",
                    "source.organizeImports",
                    "source.fixAll",
                ] },
            },
        },
        "formatting": unregistered,
        "rangeFormatting": unregistered,
        "rename": {
            "dynamicRegistration": false,
            "prepareSupport": true,
            "prepareSupportDefaultBehavior": 1,
        },
        "foldingRange": {
            "dynamicRegistration": false,
            "lineFoldingOnly": false,
            "foldingRangeKind": { "valueSet": ["comment", "imports", "region"] },
            "foldingRange": { "collapsedText": true },
        },
        "selectionRange": unregistered,
        "publishDiagnostics": {
            "versionSupport": true,
            "relatedInformation": true,
            "tagSupport": { "valueSet": [1, 2] },
            "codeDescriptionSupport": true
        },
        "callHierarchy": unregistered,
        "typeHierarchy": unregistered,
        "inlayHint": unregistered,
        })
    }

    /// The whole `initialize` capability object, so that dropping or adding any
    /// field is a deliberate change.
    #[test]
    fn test_client_capabilities_match_the_declared_object() {
        let capabilities = LspServer::client_capabilities(&PositionEncodings::DEFAULT, None);

        let symbol_kinds: Vec<u32> = (1..=26).collect();
        let retried: Vec<String> = CONTENT_MODIFIED_RETRY_METHODS
            .iter()
            .map(ToString::to_string)
            .collect();
        let expected = serde_json::json!({
            "general": {
                "positionEncodings": ["utf-8", "utf-16"],
                "staleRequestSupport": { "cancel": false, "retryOnContentModified": retried },
            },
            "textDocument": expected_text_document_capabilities(),
            "workspace": {
                "workspaceFolders": true,
                "fileOperations": { "dynamicRegistration": false, "willRename": true },
                "workspaceEdit": {
                    "documentChanges": true,
                    "resourceOperations": ["create", "rename", "delete"],
                },
                "symbol": {
                    "dynamicRegistration": false,
                    "symbolKind": { "valueSet": symbol_kinds },
                },
            },
            "window": { "workDoneProgress": true },
            "experimental": { "serverStatusNotification": true },
        });
        assert_eq!(serde_json::to_value(capabilities).unwrap(), expected);
    }

    #[test]
    fn test_client_capabilities_do_not_advertise_pull_diagnostics() {
        let text_document = LspServer::client_capabilities(&PositionEncodings::DEFAULT, None)
            .text_document
            .unwrap();

        assert!(text_document.diagnostic.is_none());
    }

    #[test]
    fn test_server_state_ready() {
        assert!(ServerState::Ready.is_ready());
    }

    #[test]
    fn test_server_state_uninitialized() {
        assert!(!ServerState::Uninitialized.is_ready());
    }

    #[test]
    fn test_server_state_initializing() {
        assert!(!ServerState::Initializing.is_ready());
    }

    #[test]
    fn test_workspace_folder_encodes_fragment_char() {
        // An unencoded `#` parses as a fragment, silently handing the server
        // the parent directory as its root.
        #[cfg(windows)]
        let (root, expected) = (
            Path::new(r"C:\home\me\dev\#work"),
            "file:///C:/home/me/dev/%23work",
        );
        #[cfg(not(windows))]
        let (root, expected) = (
            Path::new("/home/me/dev/#work"),
            "file:///home/me/dev/%23work",
        );

        let folder = workspace_folder(root).unwrap();

        assert_eq!(folder.uri.as_ref(), expected);
        assert_eq!(folder.name, "#work");
    }

    #[test]
    fn test_workspace_folder_encodes_bracket_chars() {
        #[cfg(windows)]
        let (root, expected) = (
            Path::new(r"C:\home\me\dev\[env]"),
            "file:///C:/home/me/dev/%5Benv%5D",
        );
        #[cfg(not(windows))]
        let (root, expected) = (
            Path::new("/home/me/dev/[env]"),
            "file:///home/me/dev/%5Benv%5D",
        );

        let folder = workspace_folder(root).unwrap();

        assert_eq!(folder.uri.as_ref(), expected);
        assert_eq!(folder.name, "[env]");
    }

    #[test]
    fn test_workspace_folder_rejects_relative_root() {
        let err = workspace_folder(Path::new("relative/root")).unwrap_err();
        assert_matches!(err, Error::PathToUri(_), "got {err:?}");
    }

    #[test]
    fn test_server_state_shutting_down() {
        assert!(!ServerState::ShuttingDown.is_ready());
    }

    #[test]
    fn test_server_state_shutdown() {
        assert!(!ServerState::Shutdown.is_ready());
    }

    #[test]
    fn test_server_state_equality() {
        assert_eq!(ServerState::Ready, ServerState::Ready);
        assert_ne!(ServerState::Ready, ServerState::Uninitialized);
        assert_eq!(ServerState::Shutdown, ServerState::Shutdown);
    }

    #[test]
    fn test_server_state_clone() {
        let state = ServerState::Ready;
        let cloned = state;
        assert_eq!(state, cloned);
    }

    #[test]
    fn test_server_state_debug() {
        let state = ServerState::Ready;
        let debug_str = format!("{state:?}");
        assert!(debug_str.contains("Ready"));
    }

    #[test]
    fn test_server_init_config_clone() {
        let config = ServerInitConfig::new(
            {
                let mut c = LspServerConfig::rust_analyzer();
                c.initialization_options = Some(serde_json::json!({"key": "value"}).into());
                c
            },
            WorkspaceRoots::for_test(vec![PathBuf::from("/tmp/workspace")], vec![]),
            PositionEncodings::DEFAULT,
            std::sync::Arc::default(),
        );

        #[expect(clippy::redundant_clone, reason = "the test exercises `Clone` itself")]
        let cloned = config.clone();
        assert_eq!(cloned.server_config().language_id, "rust");
        assert_eq!(cloned.workspace_roots().canonical().len(), 1);
    }

    #[test]
    fn test_server_init_config_debug() {
        let config = ServerInitConfig::new(
            LspServerConfig::pyright(),
            WorkspaceRoots::default(),
            PositionEncodings::DEFAULT,
            std::sync::Arc::default(),
        );

        let debug_str = format!("{config:?}");
        assert!(debug_str.contains("python"));
        assert!(debug_str.contains("pyright"));
    }

    #[test]
    fn test_server_init_config_with_options() {
        let init_opts = serde_json::json!({
            "settings": {
                "python": {
                    "analysis": {
                        "typeCheckingMode": "strict"
                    }
                }
            }
        });

        let mut env = crate::config::ServerEnv::default();
        env.insert(
            crate::config::EnvKey::from_static("PYTHONPATH"),
            crate::config::EnvValue::from_static("/usr/lib"),
        )
        .unwrap();

        let config = ServerInitConfig::new(
            LspServerConfig {
                language_id: LanguageId::from_static("python"),
                command: ServerCommand::from_static("pyright-langserver").into(),
                args: crate::config::ServerArgs::try_from(vec!["--stdio".to_string()]).unwrap(),
                env,
                file_patterns: vec![FilePattern::from_static("**/*.py")],
                initialization_options: Some(init_opts.into()),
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
                root_uri: RootUri::Workspace,
            },
            WorkspaceRoots::for_test(vec![PathBuf::from("/workspace")], vec![]),
            PositionEncodings::DEFAULT,
            std::sync::Arc::default(),
        );

        assert!(config.server_config().initialization_options.is_some());
        assert_eq!(config.workspace_roots().canonical().len(), 1);
    }

    #[test]
    fn test_server_init_config_empty_workspace() {
        let config = ServerInitConfig::new(
            LspServerConfig::typescript(),
            WorkspaceRoots::default(),
            PositionEncodings::DEFAULT,
            std::sync::Arc::default(),
        );

        assert_eq!(config.workspace_roots().canonical().len(), 0);
    }

    #[test]
    fn test_server_init_config_multiple_workspaces() {
        let config = ServerInitConfig::new(
            LspServerConfig::rust_analyzer(),
            WorkspaceRoots::for_test(
                vec![
                    PathBuf::from("/workspace1"),
                    PathBuf::from("/workspace2"),
                    PathBuf::from("/workspace3"),
                ],
                vec![],
            ),
            PositionEncodings::DEFAULT,
            std::sync::Arc::default(),
        );

        assert_eq!(config.workspace_roots().canonical().len(), 3);
    }

    /// #249: `has_exited` must distinguish a live child from one that has
    /// already exited, since this is the signal the respawn path relies on
    /// to detect a crashed LSP server.
    ///
    /// Unix-only: spawns a real `sleep` subprocess, which is unavailable on
    /// the Windows CI runner.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_has_exited_reflects_child_process_state() {
        use lsp_types::ServerCapabilities;

        let mut mock_child = tokio::process::Command::new("sleep")
            .arg("2")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let mock_stdin = mock_child.stdin.take().unwrap();
        let mock_stdout = mock_child.stdout.take().unwrap();

        let transport = LspTransport::new(mock_stdin, mock_stdout);
        let client = LspClient::from_transport(LspServerConfig::rust_analyzer(), transport);

        let mut server = LspServer {
            client,
            capabilities: ServerCapabilities::default(),
            position_encoding: PositionEncodingKind::UTF8,
            child: Some(ServerProcess::from_unbound(mock_child)),
            init_config: crate::test_lsp::init_config_for(LspServerConfig::rust_analyzer()),
        };

        assert!(
            !server.has_exited().unwrap(),
            "freshly spawned `sleep 2` should still be running"
        );

        server.child.as_mut().unwrap().kill().await.unwrap();
        // `kill().await` waits for the process to actually exit, so the
        // very next `try_wait` reliably observes it as gone.
        assert!(
            server.has_exited().unwrap(),
            "killed child must report as exited"
        );
    }

    /// A live child whose message loop has stopped must be reported dead.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_is_dead_when_message_loop_finished_but_child_alive() {
        let mut server = fake_lsp_server_with_dead_loop_and_live_child();

        tokio::time::timeout(Duration::from_secs(2), async {
            while !server.client.is_message_loop_finished() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        assert!(!server.has_exited().unwrap());
        assert!(server.is_dead().unwrap());
    }

    /// A server that never answers `shutdown` fails the handshake with the
    /// request timeout, well inside `SHUTDOWN_TIMEOUT`, and still stops its
    /// message loop.
    #[tokio::test(start_paused = true)]
    async fn test_shutdown_reports_handshake_timeout_within_deadline() {
        let (client, _fake_server) = crate::test_lsp::fake_lsp_client();
        let probe = client.clone();
        let server = LspServer {
            client,
            capabilities: lsp_types::ServerCapabilities::default(),
            position_encoding: PositionEncodingKind::UTF8,
            child: None,
            init_config: crate::test_lsp::init_config_for(LspServerConfig::rust_analyzer()),
        };

        let started = Instant::now();
        let result = server.shutdown().await;

        assert_matches!(result, Err(Error::Timeout(_)), "got {result:?}");
        assert!(started.elapsed() <= SHUTDOWN_TIMEOUT);
        assert_matches!(probe.state().await, ServerState::Shutdown);
    }

    #[tokio::test]
    async fn test_is_dead_false_for_childless_fixture() {
        let mut server = fake_lsp_server();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!server.is_dead().unwrap());
    }

    #[tokio::test]
    async fn test_lsp_server_getters() {
        use lsp_types::ServerCapabilities;

        let transport = crate::test_lsp::inert_transport();
        let client = LspClient::from_transport(LspServerConfig::rust_analyzer(), transport);

        let server = LspServer {
            client,
            capabilities: ServerCapabilities::default(),
            position_encoding: PositionEncodingKind::UTF8,
            child: None,
            init_config: crate::test_lsp::init_config_for(LspServerConfig::rust_analyzer()),
        };

        assert_eq!(server.position_encoding(), PositionEncodingKind::UTF8);
        assert!(server.capabilities().text_document_sync.is_none());

        let debug_str = format!("{server:?}");
        assert!(debug_str.contains("LspServer"));
        assert!(debug_str.contains("<process>"));
    }

    #[test]
    fn test_spawn_error_classifies_not_found() {
        use std::io::{Error as IoError, ErrorKind};

        let missing = spawn_error(
            ServerCommand::from_static("x"),
            IoError::from(ErrorKind::NotFound),
        );
        assert_matches!(missing, Error::ServerNotFound { .. });
        let denied = spawn_error(
            ServerCommand::from_static("x"),
            IoError::from(ErrorKind::PermissionDenied),
        );
        assert_matches!(denied, Error::ServerSpawnFailed { .. });
    }

    #[tokio::test]
    async fn test_spawn_nonexistent_command_is_server_not_found() {
        let mut server_config = LspServerConfig::rust_analyzer();
        server_config.command = ServerCommand::from_static("nonexistent-lsp-cmd-xyz").into();
        let config = ServerInitConfig::new(
            server_config,
            WorkspaceRoots::default(),
            PositionEncodings::DEFAULT,
            std::sync::Arc::default(),
        );
        let err = LspServer::spawn(config).await.unwrap_err();
        assert_matches!(err, Error::ServerNotFound { .. }, "got {err:?}");
    }

    #[tokio::test]
    async fn test_is_connection_loss_excludes_server_replies() {
        let join_error = tokio::spawn(async { panic!("receiver died") })
            .await
            .unwrap_err();
        assert!(is_connection_loss(&Error::ServerTerminated));
        assert!(is_connection_loss(&Error::TaskFailed {
            task: BackgroundTask::LspReceiver,
            source: join_error,
        }));
        assert!(!is_connection_loss(&Error::StdioCapture(
            StdioStream::Stdin
        )));
        assert!(!is_connection_loss(&Error::LspServerError(JsonRpcError {
            code: -32603,
            message: "bad".to_string(),
            data: None,
        })));
    }

    /// A server that answers `initialize` with an error and then exits keeps
    /// its own error instead of being reported as an early exit.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_spawn_keeps_servers_own_initialize_error_when_it_exits_afterwards() {
        let dir = tempfile::TempDir::new().unwrap();
        let config = crate::test_lsp::sh_script_init_config(
            dir.path(),
            &crate::test_lsp::with_read_preamble(
                r#"body='{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"rejected by server"}}'
printf 'Content-Length: %d\r\n\r\n%s' ${#body} "$body"
"#,
            ),
        );

        let err = LspServer::spawn(config).await.unwrap_err();

        assert_matches!(
            &err,
            Error::LspInitFailed { phase: InitPhase::Initialize, cause, .. }
                if matches!(**cause, Error::LspServerError(JsonRpcError { code: -32603, .. })),
            "got {err:?}"
        );
        assert!(err.to_string().contains("rejected by server"), "{err}");
    }

    /// Connection lost while the child is still running: the error keeps the
    /// "initialize failed" context rather than a bare transport error.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_spawn_connection_loss_with_live_child_is_lsp_init_failed() {
        let dir = tempfile::TempDir::new().unwrap();
        let config = crate::test_lsp::sh_script_init_config(dir.path(), "exec 1>&-\nsleep 5\n");

        let err = LspServer::spawn(config).await.unwrap_err();

        assert_matches!(
            &err,
            Error::LspInitFailed {
                phase: InitPhase::Initialize,
                ..
            },
            "got {err:?}"
        );
        assert!(
            err.to_string().contains("Initialize request failed"),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_spawn_exiting_before_initialize_reply_is_server_exited_during_init() {
        let dir = tempfile::TempDir::new().unwrap();
        let config = crate::test_lsp::sh_script_init_config(dir.path(), "exit 1\n");

        let err = LspServer::spawn(config).await.unwrap_err();

        assert_matches!(
            err,
            Error::ServerExitedDuringInit {
                exit_code: Some(1),
                ..
            },
            "got {err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_unbound_server_gets_the_real_process_id() {
        assert_eq!(
            initialize_process_id(Binding::Unbound),
            Some(i32::try_from(std::process::id()).unwrap())
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_bound_server_gets_no_process_id() {
        assert_eq!(initialize_process_id(Binding::Bound), None);
    }

    /// A server guarded by a lifeline watchdog must not be handed the mcpls
    /// pid to watch: it could exit before the watchdog has frozen its tree.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_spawn_sends_null_process_id_while_a_lifeline_is_bound() {
        let dir = tempfile::TempDir::new().unwrap();
        let dump = dir.path().join("request");
        let script = format!(
            "read -r header\nread -r _\nhead -c \"$(printf %s \"$header\" | tr -dc 0-9)\" > '{}'\nexit 1\n",
            dump.display()
        );
        let config = crate::test_lsp::sh_script_init_config(dir.path(), &script);

        LspServer::spawn(config).await.unwrap_err();

        let request = std::fs::read_to_string(&dump).unwrap();
        assert!(request.contains(r#""processId":null"#), "got {request}");
    }

    /// #534: what the server printed before exiting reaches the error.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_spawn_exit_during_init_carries_stderr() {
        let dir = tempfile::TempDir::new().unwrap();
        let config = crate::test_lsp::sh_script_init_config(
            dir.path(),
            "echo 'fatal: bad toolchain' >&2\nexit 1\n",
        );

        let err = LspServer::spawn(config).await.unwrap_err();

        let Error::ServerExitedDuringInit {
            stderr: Some(stderr),
            ..
        } = &err
        else {
            panic!("got {err:?}");
        };
        assert_eq!(stderr.head(), "fatal: bad toolchain");
        assert!(err.to_string().contains("stderr: fatal: bad toolchain"));
    }

    /// A server that rejects `initialize` and prints its reason just before
    /// exiting must not lose that last line.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_spawn_rejection_keeps_stderr_written_just_before_exit() {
        let dir = tempfile::TempDir::new().unwrap();
        let config = crate::test_lsp::sh_script_init_config(
            dir.path(),
            &crate::test_lsp::with_read_preamble(
                r#"body='{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"rejected by server"}}'
printf 'Content-Length: %d\r\n\r\n%s' ${#body} "$body"
# Shell-only pause: an external `sleep` can take longer than the 100 ms EOF grace just to start on a loaded macOS runner.
i=0; while [ $i -lt 300 ]; do i=$((i+1)); done
echo 'fatal: bad toolchain' >&2
"#,
            ),
        );

        let err = LspServer::spawn(config).await.unwrap_err();

        let Error::LspInitFailed {
            stderr: Some(stderr),
            ..
        } = &err
        else {
            panic!("got {err:?}");
        };
        assert_eq!(stderr.head(), "fatal: bad toolchain");
    }

    /// #534: a server that hangs after writing to stderr times out with its
    /// output attached.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_spawn_initialize_timeout_carries_stderr() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = crate::test_lsp::sh_script_init_config(
            dir.path(),
            "echo 'indexing forever' >&2\nsleep 5\n",
        );
        config.server_config.timeout_seconds = TimeoutSecs::new(1).unwrap();

        let err = LspServer::spawn(config).await.unwrap_err();

        let Error::LspInitFailed {
            stderr: Some(stderr),
            ..
        } = &err
        else {
            panic!("got {err:?}");
        };
        assert_eq!(stderr.head(), "indexing forever");
    }

    /// #612: a secret of another configured server, handed in through the
    /// init config, is hidden from this server's output although its own
    /// configuration does not name it.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_spawn_hides_another_servers_secret_from_stderr() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = crate::test_lsp::sh_script_init_config(
            dir.path(),
            "echo \"seen=$OTHER_VALUE own=$API_TOKEN\" >&2\nexit 1\n",
        );
        config
            .server_config
            .env
            .insert(
                crate::config::EnvKey::from_static("OTHER_VALUE"),
                crate::config::EnvValue::from_static("bravo-secret-222"),
            )
            .unwrap();
        config
            .server_config
            .env
            .insert(
                crate::config::EnvKey::from_static("API_TOKEN"),
                crate::config::EnvValue::from_static("s3cr3t-value"),
            )
            .unwrap();
        config.redactions = std::sync::Arc::new(Redactions::new([(
            "B_TOKEN".to_owned(),
            "bravo-secret-222".to_owned(),
        )]));

        let err = LspServer::spawn(config).await.unwrap_err();

        let text = err.to_string();
        assert!(text.contains("seen=[redacted:B_TOKEN]"), "{text}");
        assert!(text.contains("own=[redacted:API_TOKEN]"), "{text}");
    }

    /// Values configured in `env` never reach the error text.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_spawn_stderr_redacts_configured_env_values() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = crate::test_lsp::sh_script_init_config(
            dir.path(),
            "echo \"token=$API_TOKEN toolchain=$RUSTUP_TOOLCHAIN\" >&2\nexit 1\n",
        );
        config
            .server_config
            .env
            .insert(
                crate::config::EnvKey::from_static("RUSTUP_TOOLCHAIN"),
                crate::config::EnvValue::from_static("nightly-2024-01-01"),
            )
            .unwrap();
        config
            .server_config
            .env
            .insert(
                crate::config::EnvKey::from_static("API_TOKEN"),
                crate::config::EnvValue::from_static("s3cr3t-value"),
            )
            .unwrap();

        let err = LspServer::spawn(config).await.unwrap_err();

        let text = err.to_string();
        assert!(text.contains("token=[redacted:API_TOKEN]"), "{text}");
        assert!(text.contains("toolchain=nightly-2024-01-01"), "{text}");
        assert!(!text.contains("s3cr3t-value"), "{text}");
    }

    #[test]
    fn test_log_spawn_hides_argument_values() {
        use tracing_subscriber::prelude::*;

        use crate::test_lsp::CapturedLogs;

        let mut config = LspServerConfig::rust_analyzer();
        config.args = crate::config::ServerArgs::new(["--api-key=SuperSecretArg456"]).unwrap();
        let redactions = Redactions::for_server(&config, std::iter::empty());
        let logs = CapturedLogs::default();
        let info_only = tracing_subscriber::registry()
            .with(tracing_subscriber::filter::LevelFilter::INFO)
            .with(logs.clone());

        tracing::subscriber::with_default(info_only, || {
            LspServer::log_spawn(&config, &redactions);
        });

        let output = format!("{:?} {:?}", logs.messages(), logs.fields());
        assert!(output.contains("args=1"), "{output}");
        assert!(!output.contains("SuperSecretArg456"), "{output}");
    }

    /// FR-012: a panic while starting one server is that server's failure.
    #[tokio::test]
    async fn contain_attributes_a_panic_to_its_own_server() {
        let config = crate::test_lsp::init_config_for(LspServerConfig::rust_analyzer());

        let outcome = contain(&config, async { panic!("start boom") }).await;

        assert_matches!(
            outcome,
            ServerStartOutcome::Failed(failure)
                if failure.server_id == config.server_config.id()
                    && matches!(failure.reason, StartupFailure::InitTaskPanicked)
        );
    }

    #[tokio::test]
    async fn contain_reports_a_spawn_error_as_that_servers_failure() {
        let config = crate::test_lsp::init_config_for(LspServerConfig::rust_analyzer());

        let outcome = contain(&config, async { Err(Error::ServerTerminated) }).await;

        assert_matches!(
            outcome,
            ServerStartOutcome::Failed(failure) if matches!(failure.reason, StartupFailure::Spawn(_))
        );
    }

    /// `window/logMessage` and `window/showMessage` text echoing configured
    /// secrets is redacted before it reaches the notification lane (#554).
    #[cfg(unix)]
    #[tokio::test]
    async fn test_spawn_redacts_secrets_in_server_log_and_show_messages() {
        let dir = tempfile::TempDir::new().unwrap();
        let script = r#"body='{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}'
printf 'Content-Length: %d\r\n\r\n%s' ${#body} "$body"
body="{\"jsonrpc\":\"2.0\",\"method\":\"window/logMessage\",\"params\":{\"type\":3,\"message\":\"env=$API_TOKEN arg=$1\"}}"
printf 'Content-Length: %d\r\n\r\n%s' ${#body} "$body"
body="{\"jsonrpc\":\"2.0\",\"method\":\"window/showMessage\",\"params\":{\"type\":3,\"message\":\"env=$API_TOKEN\"}}"
printf 'Content-Length: %d\r\n\r\n%s' ${#body} "$body"
sleep 5
"#;
        let mut config = crate::test_lsp::sh_script_init_config(
            dir.path(),
            &crate::test_lsp::with_read_preamble(script),
        );
        config.server_config.args = crate::config::ServerArgs::new(
            config
                .server_config
                .args
                .iter()
                .cloned()
                .chain(["--api-key=SuperSecretArg456".to_string()]),
        )
        .unwrap();
        config
            .server_config
            .env
            .insert(
                crate::config::EnvKey::from_static("API_TOKEN"),
                crate::config::EnvValue::from_static("SuperSecretValue123"),
            )
            .unwrap();

        let SpawnedServer {
            server: _server,
            lanes,
        } = LspServer::spawn(config).await.unwrap();
        let mut rx = lanes.notifications.messages;
        let mut texts = Vec::new();
        for _ in 0..2 {
            let notification = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            texts.push(format!("{notification:?}"));
        }

        let joined = texts.join("\n");
        assert!(!joined.contains("SuperSecretValue123"), "{joined}");
        assert!(!joined.contains("SuperSecretArg456"), "{joined}");
        assert!(joined.contains("[redacted:API_TOKEN]"), "{joined}");
        assert!(joined.contains("[redacted:api-key]"), "{joined}");
    }

    /// A secret echoed into a mistyped `initialize` result reaches the serde
    /// error text, which is redacted too (#554).
    #[cfg(unix)]
    #[tokio::test]
    async fn test_spawn_redacts_secrets_in_initialize_decode_error() {
        let dir = tempfile::TempDir::new().unwrap();
        let script = r#"body='{"jsonrpc":"2.0","id":1,"result":{"capabilities":"SuperSecretValue123"}}'
printf 'Content-Length: %d\r\n\r\n%s' ${#body} "$body"
sleep 5
"#;
        let mut config = crate::test_lsp::sh_script_init_config(
            dir.path(),
            &crate::test_lsp::with_read_preamble(script),
        );
        config
            .server_config
            .env
            .insert(
                crate::config::EnvKey::from_static("API_TOKEN"),
                crate::config::EnvValue::from_static("SuperSecretValue123"),
            )
            .unwrap();

        let err = LspServer::spawn(config).await.unwrap_err();

        let text = err.to_string();
        assert!(!text.contains("SuperSecretValue123"), "{text}");
    }

    /// The server's own `initialize` error text is redacted (#554).
    #[cfg(unix)]
    #[tokio::test]
    async fn test_spawn_redacts_secrets_in_initialize_error_message() {
        let dir = tempfile::TempDir::new().unwrap();
        let script = r#"body="{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32603,\"message\":\"bad token $API_TOKEN\"}}"
printf 'Content-Length: %d\r\n\r\n%s' ${#body} "$body"
sleep 5
"#;
        let mut config = crate::test_lsp::sh_script_init_config(
            dir.path(),
            &crate::test_lsp::with_read_preamble(script),
        );
        config
            .server_config
            .env
            .insert(
                crate::config::EnvKey::from_static("API_TOKEN"),
                crate::config::EnvValue::from_static("SuperSecretValue123"),
            )
            .unwrap();

        let err = LspServer::spawn(config).await.unwrap_err();

        let text = err.to_string();
        assert!(text.contains("[redacted:API_TOKEN]"), "{text}");
        assert!(!text.contains("SuperSecretValue123"), "{text}");
    }

    /// Regression guard for the drain: a server flooding stderr both before
    /// and after it answers `initialize` must never block or lose its pipe
    /// (`EPIPE`/`SIGPIPE`) once `spawn` has returned.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_spawn_keeps_draining_stderr_after_initialize() {
        let dir = tempfile::TempDir::new().unwrap();
        let marker = dir.path().join("flooded");
        let script = format!(
            r#"head -c 200000 /dev/zero | tr '\0' 'e' >&2
body='{{"jsonrpc":"2.0","id":1,"result":{{"capabilities":{{}}}}}}'
printf 'Content-Length: %d\r\n\r\n%s' ${{#body}} "$body"
sleep 0.3
head -c 200000 /dev/zero | tr '\0' 'e' >&2 && echo done > '{}'
sleep 5
"#,
            marker.display()
        );
        let config = crate::test_lsp::sh_script_init_config(
            dir.path(),
            &crate::test_lsp::with_read_preamble(&script),
        );

        let mut server = LspServer::spawn(config).await.unwrap().server;

        let flooded = tokio::time::timeout(Duration::from_secs(5), async {
            while !marker.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(
            flooded.is_ok(),
            "server's post-initialize stderr flood did not complete"
        );
        assert!(!server.has_exited().unwrap());
    }

    /// Wire-level regressions for the `initialize` request. The tests
    /// capture the real bytes `LspServer::initialize` writes over an
    /// in-memory duplex pipe standing in for the LSP server. Mirrors the
    /// `fake_lsp_client`/`FakeServer` pattern in
    /// `client.rs::tests::retry_behavior`.
    mod initialize_wire {

        use tempfile::TempDir;
        use tokio::io::BufReader;

        use super::*;
        use crate::config::ServerId;
        use crate::test_lsp::{
            fake_lsp_client, read_framed_message, write_response as write_success_response,
        };

        #[tokio::test]
        async fn test_initialize_sends_configured_position_encodings() {
            let (client, mut server) = fake_lsp_client();

            let config = ServerInitConfig::new(
                LspServerConfig::rust_analyzer(),
                WorkspaceRoots::default(),
                PositionEncodings::new(vec![PositionEncoding::Utf32, PositionEncoding::Utf8])
                    .unwrap(),
                std::sync::Arc::default(),
            );

            let init_task =
                tokio::spawn(async move { LspServer::initialize(&client, &config).await });

            let mut reader = BufReader::new(&mut server.write_stdout);
            let request = read_framed_message(&mut reader).await;

            assert_eq!(request["method"], "initialize");
            assert_eq!(
                request["params"]["capabilities"]["general"]["positionEncodings"],
                serde_json::json!(["utf-32", "utf-8"]),
                "initialize request must carry the configured encoding order, not the \
                 hardcoded [UTF8, UTF16] default"
            );

            write_success_response(
                &mut server.read_half_stdin,
                &request["id"].clone(),
                serde_json::json!({ "capabilities": {} }),
            )
            .await;

            // The response written above must let `initialize` complete successfully.
            init_task.await.unwrap().unwrap();
        }

        /// #973/#1016/#1163: the reported server name decides the references
        /// quirk, and writing `initialized` anchors the cold window.
        #[tokio::test]
        async fn test_initialize_records_the_references_quirk_and_the_cold_anchor() {
            for (info, expected) in [
                (
                    serde_json::json!({"name": "typescript-go", "version": "7.0.2"}),
                    ReferencesQuirk::DeclarationsAsReferences,
                ),
                (
                    serde_json::json!({"name": "typescript", "version": "7.1.2"}),
                    ReferencesQuirk::DeclarationsAsReferences,
                ),
                (
                    serde_json::json!({"name": "typescript-go-2"}),
                    ReferencesQuirk::Standard,
                ),
                (serde_json::Value::Null, ReferencesQuirk::Standard),
            ] {
                let (client, mut server) = fake_lsp_client();
                let config = crate::test_lsp::init_config_for(LspServerConfig::rust_analyzer());
                let probe = client.clone();
                assert_eq!(
                    probe.load_window().cold_anchor(),
                    crate::lsp::ColdAnchor::Pending
                );
                let init_task =
                    tokio::spawn(async move { LspServer::initialize(&client, &config).await });

                let mut reader = BufReader::new(&mut server.write_stdout);
                let request = read_framed_message(&mut reader).await;
                let mut result = serde_json::json!({ "capabilities": {} });
                if !info.is_null() {
                    result["serverInfo"] = info;
                }
                write_success_response(&mut server.read_half_stdin, &request["id"], result).await;
                init_task.await.unwrap().unwrap();

                assert_eq!(probe.references_quirk(), expected);
                assert_ne!(
                    probe.load_window().cold_anchor(),
                    crate::lsp::ColdAnchor::Pending
                );
            }
        }

        /// The three client frames of a handshake: `initialize`, `initialized`
        /// and `workspace/didChangeConfiguration`.
        struct Handshake {
            initialize: serde_json::Value,
            initialized: serde_json::Value,
            configuration: serde_json::Value,
        }

        async fn handshake_with_settings(settings_json: Option<&str>) -> Handshake {
            let (client, mut server) = fake_lsp_client();
            let mut server_config = LspServerConfig::rust_analyzer();
            server_config.settings = settings_json.map(|json| serde_json::from_str(json).unwrap());
            let config = crate::test_lsp::init_config_for(server_config);
            let init_task =
                tokio::spawn(async move { LspServer::initialize(&client, &config).await });

            let mut reader = BufReader::new(&mut server.write_stdout);
            let initialize = read_framed_message(&mut reader).await;
            assert_eq!(initialize["method"], "initialize");
            write_success_response(
                &mut server.read_half_stdin,
                &initialize["id"].clone(),
                serde_json::json!({ "capabilities": {} }),
            )
            .await;
            let initialized = read_framed_message(&mut reader).await;
            let configuration = read_framed_message(&mut reader).await;
            init_task.await.unwrap().unwrap();
            Handshake {
                initialize,
                initialized,
                configuration,
            }
        }

        #[tokio::test]
        async fn test_initialize_pushes_null_settings_right_after_initialized() {
            let wire = handshake_with_settings(None).await;

            assert_eq!(wire.initialized["method"], "initialized");
            assert_eq!(
                wire.configuration["method"],
                "workspace/didChangeConfiguration"
            );
            assert_eq!(
                wire.configuration["params"],
                serde_json::json!({ "settings": null })
            );
        }

        #[tokio::test]
        async fn test_initialize_pushes_configured_settings_and_advertises_configuration() {
            let wire =
                handshake_with_settings(Some(r#"{"python.analysis.typeCheckingMode": "strict"}"#))
                    .await;

            assert_eq!(
                wire.initialize["params"]["capabilities"]["workspace"]["configuration"],
                serde_json::json!(true)
            );
            assert_eq!(
                wire.configuration["params"],
                serde_json::json!({
                    "settings": { "python": { "analysis": { "typeCheckingMode": "strict" } } }
                })
            );
        }

        #[tokio::test]
        async fn test_initialize_pushes_gopls_flat_and_yaml_url_keys_on_the_wire() {
            let wire = handshake_with_settings(Some(
                r#"{"gopls":{"ui.semanticTokens":true},
                    "yaml.schemas":{"https://json.schemastore.org/x.json":"*.yml"}}"#,
            ))
            .await;

            let settings =
                serde_json::to_string(&wire.configuration["params"]["settings"]).unwrap();
            assert!(
                settings.contains(r#""gopls":{"ui.semanticTokens":true}"#),
                "{settings}"
            );
            assert!(
                settings.contains(
                    r#""yaml":{"schemas":{"https://json.schemastore.org/x.json":"*.yml"}}"#
                ),
                "{settings}"
            );
        }

        #[test]
        fn test_workspace_configuration_not_advertised_without_settings() {
            let workspace = LspServer::client_capabilities(&PositionEncodings::DEFAULT, None)
                .workspace
                .unwrap();
            assert_eq!(workspace.configuration, None);
        }

        #[tokio::test]
        async fn test_initialize_advertises_stale_request_support() {
            let (client, mut server) = fake_lsp_client();

            let config = ServerInitConfig::new(
                LspServerConfig::rust_analyzer(),
                WorkspaceRoots::default(),
                PositionEncodings::DEFAULT,
                std::sync::Arc::default(),
            );

            let init_task =
                tokio::spawn(async move { LspServer::initialize(&client, &config).await });

            let mut reader = BufReader::new(&mut server.write_stdout);
            let request = read_framed_message(&mut reader).await;
            let params: InitializeParams =
                serde_json::from_value(request["params"].clone()).unwrap();
            let stale_request_support = params
                .capabilities
                .general
                .unwrap()
                .stale_request_support
                .unwrap();

            assert_eq!(request["method"], "initialize");
            assert!(
                !stale_request_support.cancel,
                "mcpls does not implement active in-flight request cancellation"
            );
            assert_eq!(
                stale_request_support.retry_on_content_modified,
                CONTENT_MODIFIED_RETRY_METHODS
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
                "the wire-advertised capability must match the methods LspClient::request \
                 actually retries -32801 for, not drift from it"
            );

            write_success_response(
                &mut server.read_half_stdin,
                &request["id"].clone(),
                serde_json::json!({ "capabilities": {} }),
            )
            .await;

            init_task.await.unwrap().unwrap();
        }

        #[tokio::test]
        async fn test_initialize_advertises_server_status_notification_support() {
            let (client, mut server) = fake_lsp_client();

            let config = ServerInitConfig::new(
                LspServerConfig::rust_analyzer(),
                WorkspaceRoots::default(),
                PositionEncodings::DEFAULT,
                std::sync::Arc::default(),
            );

            let init_task =
                tokio::spawn(async move { LspServer::initialize(&client, &config).await });

            let mut reader = BufReader::new(&mut server.write_stdout);
            let request = read_framed_message(&mut reader).await;

            assert_eq!(request["method"], "initialize");
            assert_eq!(
                request["params"]["capabilities"]["experimental"]["serverStatusNotification"],
                serde_json::json!(true),
                "without this, rust-analyzer never emits experimental/serverStatus and the \
                 indexing-readiness gate in Translator::wait_for_indexing_ready is a \
                 permanent no-op"
            );

            write_success_response(
                &mut server.read_half_stdin,
                &request["id"].clone(),
                serde_json::json!({ "capabilities": {} }),
            )
            .await;

            init_task.await.unwrap().unwrap();
        }

        #[tokio::test]
        async fn test_initialize_advertises_hierarchical_document_symbols() {
            let (client, mut server) = fake_lsp_client();

            let config = ServerInitConfig::new(
                LspServerConfig::rust_analyzer(),
                WorkspaceRoots::default(),
                PositionEncodings::DEFAULT,
                std::sync::Arc::default(),
            );

            let init_task =
                tokio::spawn(async move { LspServer::initialize(&client, &config).await });

            let mut reader = BufReader::new(&mut server.write_stdout);
            let request = read_framed_message(&mut reader).await;
            let params: InitializeParams =
                serde_json::from_value(request["params"].clone()).unwrap();
            let document_symbol = params
                .capabilities
                .text_document
                .unwrap()
                .document_symbol
                .unwrap();

            assert_eq!(request["method"], "initialize");
            assert_eq!(document_symbol.dynamic_registration, Some(false));
            assert_eq!(
                document_symbol.hierarchical_document_symbol_support,
                Some(true)
            );
            assert_eq!(
                document_symbol.symbol_kind.unwrap().value_set,
                Some(advertised_symbol_kinds())
            );

            write_success_response(
                &mut server.read_half_stdin,
                &request["id"].clone(),
                serde_json::json!({ "capabilities": {} }),
            )
            .await;

            init_task.await.unwrap().unwrap();
        }

        fn canonical_root(dir: &TempDir) -> PathBuf {
            dunce::canonicalize(dir.path()).unwrap()
        }

        fn with_root_uri(root_uri: RootUri) -> LspServerConfig {
            LspServerConfig {
                root_uri,
                ..LspServerConfig::rust_analyzer()
            }
        }

        fn entry(language: &str, root_uri_line: &str) -> LspServerConfig {
            toml::from_str(&format!(
                "language_id = \"{language}\"\ncommand = \"tsls\"\n{root_uri_line}\n"
            ))
            .unwrap()
        }

        async fn sent_root_uri(
            server_config: LspServerConfig,
            roots: Vec<PathBuf>,
            trust: SpawnTrust,
        ) -> serde_json::Value {
            initialize_against(server_config, roots, trust, serde_json::json!({})).await
        }

        /// Initializes against a fake server answering with `capabilities`,
        /// and returns the `rootUri` it received.
        async fn initialize_against(
            server_config: LspServerConfig,
            roots: Vec<PathBuf>,
            trust: SpawnTrust,
            capabilities: serde_json::Value,
        ) -> serde_json::Value {
            let (client, mut server) = fake_lsp_client();
            let config = ServerInitConfig::new(
                server_config,
                WorkspaceRoots::for_test(roots, vec![]),
                PositionEncodings::DEFAULT,
                std::sync::Arc::default(),
            )
            .with_trust(trust);

            let init_task =
                tokio::spawn(async move { LspServer::initialize(&client, &config).await });

            let mut reader = BufReader::new(&mut server.write_stdout);
            let request = read_framed_message(&mut reader).await;
            write_success_response(
                &mut server.read_half_stdin,
                &request["id"].clone(),
                serde_json::json!({ "capabilities": capabilities }),
            )
            .await;
            init_task.await.unwrap().unwrap();

            request["params"]["rootUri"].clone()
        }

        #[rstest::rstest]
        #[case::no_folder_support(RootUri::Workspace, 2, serde_json::json!({}), true)]
        #[case::folders_unsupported(
            RootUri::Workspace,
            2,
            serde_json::json!({"workspace": {"workspaceFolders": {"supported": false}}}),
            true
        )]
        #[case::folders_supported(
            RootUri::Workspace,
            2,
            serde_json::json!({"workspace": {"workspaceFolders": {"supported": true}}}),
            false
        )]
        #[case::single_root(RootUri::Workspace, 1, serde_json::json!({}), false)]
        #[case::root_withheld(RootUri::None, 2, serde_json::json!({}), false)]
        #[case::server_per_root(RootUri::PerRoot, 2, serde_json::json!({}), false)]
        #[tokio::test]
        async fn test_warns_when_only_the_first_root_is_served(
            #[case] root_uri: RootUri,
            #[case] root_count: usize,
            #[case] capabilities: serde_json::Value,
            #[case] warns: bool,
        ) {
            use tracing_subscriber::layer::SubscriberExt as _;

            let dirs: Vec<TempDir> = (0..root_count).map(|_| TempDir::new().unwrap()).collect();
            let roots = dirs.iter().map(canonical_root).collect();
            let logs = crate::test_lsp::CapturedLogs::default();
            let _guard =
                tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));

            initialize_against(
                with_root_uri(root_uri),
                roots,
                SpawnTrust::Trusted,
                capabilities,
            )
            .await;

            assert_eq!(
                logs.messages()
                    .iter()
                    .any(|message| message.contains("only the first workspace root")),
                warns,
                "{:?}",
                logs.messages()
            );
        }

        /// Neither server advertises workspace folders, yet both serve every root.
        #[rstest::rstest]
        #[case::clangd("clangd", false)]
        #[case::typescript_language_server("typescript-language-server", false)]
        #[case::another("rust-analyzer", true)]
        #[tokio::test]
        async fn test_no_first_root_warning_for_a_server_that_serves_every_root(
            #[case] command: &'static str,
            #[case] warns: bool,
        ) {
            use tracing_subscriber::layer::SubscriberExt as _;

            let dirs: Vec<TempDir> = (0..2).map(|_| TempDir::new().unwrap()).collect();
            let logs = crate::test_lsp::CapturedLogs::default();
            let _guard =
                tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
            let mut server_config = with_root_uri(RootUri::Workspace);
            server_config.command = ServerCommand::from_static(command).into();

            initialize_against(
                server_config,
                dirs.iter().map(canonical_root).collect(),
                SpawnTrust::Trusted,
                serde_json::json!({}),
            )
            .await;

            assert_eq!(
                logs.messages()
                    .iter()
                    .any(|message| message.contains("only the first workspace root")),
                warns,
                "{:?}",
                logs.messages()
            );
        }

        #[cfg(unix)]
        #[rstest::rstest]
        #[case::untrusted(RootUri::Workspace, true, true)]
        #[case::untrusted_root_off(RootUri::None, true, false)]
        #[case::trusted(RootUri::Workspace, false, false)]
        #[tokio::test]
        async fn test_failed_initialize_explains_a_root_uri_withheld_by_untrusted_mode(
            #[case] root_uri: RootUri,
            #[case] untrusted: bool,
            #[case] hinted: bool,
        ) {
            let (workspace, server_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
            let roots = WorkspaceRoots::for_test(vec![canonical_root(&workspace)], vec![]);
            let script = server_dir.path().join("server.sh");
            std::fs::write(&script, "exit 1\n").unwrap();
            let mut server_config = with_root_uri(root_uri);
            // An instance of the entry `sh`: the flag takes the entry's id.
            server_config.name = Some(ServerId::from_static("sh#1"));
            server_config.command = ServerCommand::from_static("sh").into();
            server_config.args =
                crate::config::ServerArgs::new([script.to_string_lossy().to_string()]).unwrap();
            let trust = if untrusted {
                SpawnTrust::Untrusted(UntrustedVetting::new(
                    roots.clone(),
                    ServerCommand::from_static("sh"),
                    ServerId::from_static("sh"),
                ))
            } else {
                SpawnTrust::Trusted
            };
            let config = ServerInitConfig::new(
                server_config,
                roots,
                PositionEncodings::DEFAULT,
                std::sync::Arc::default(),
            )
            .with_trust(trust);

            let error = LspServer::spawn(config).await.map(|_| ()).unwrap_err();

            let message = error.to_string();
            assert_eq!(message.contains("sent no rootUri"), hinted, "{message}");
            assert_eq!(
                message.contains("pass `--allow-root-uri sh` only if you trust the workspace"),
                hinted,
                "{message}"
            );
        }

        #[rstest::rstest]
        #[case::workspace(with_root_uri(RootUri::Workspace), true)]
        #[case::none(with_root_uri(RootUri::None), false)]
        #[case::default_typescript(LspServerConfig::typescript(), false)]
        #[case::renamed_typescript_wrapper(entry("typescript", ""), false)]
        #[case::typescript_react(entry("typescriptreact", ""), false)]
        #[case::javascript(entry("javascript", ""), false)]
        #[case::javascript_react(entry("javascriptreact", ""), false)]
        #[case::typescript_opt_in(entry("typescript", "root_uri = \"workspace\""), true)]
        #[case::other_language(entry("php", ""), true)]
        #[tokio::test]
        async fn test_root_uri_is_the_first_workspace_root_unless_withheld(
            #[case] server_config: LspServerConfig,
            #[case] sent: bool,
        ) {
            let (first, second) = (TempDir::new().unwrap(), TempDir::new().unwrap());
            let roots = vec![canonical_root(&first), canonical_root(&second)];
            let expected = if sent {
                serde_json::json!(try_path_to_uri(&roots[0]).unwrap().as_ref())
            } else {
                serde_json::Value::Null
            };

            assert_eq!(
                sent_root_uri(server_config, roots, SpawnTrust::Trusted).await,
                expected
            );
        }

        #[tokio::test]
        async fn test_root_uri_is_null_without_a_workspace_root() {
            assert_eq!(
                sent_root_uri(
                    with_root_uri(RootUri::Workspace),
                    vec![],
                    SpawnTrust::Trusted
                )
                .await,
                serde_json::Value::Null
            );
        }

        #[tokio::test]
        async fn test_root_uri_is_null_in_an_untrusted_workspace() {
            let dir = TempDir::new().unwrap();
            let roots = vec![canonical_root(&dir)];
            let trust = SpawnTrust::Untrusted(UntrustedVetting::new(
                WorkspaceRoots::for_test(roots.clone(), vec![]),
                ServerCommand::from_static("rust-analyzer"),
                ServerId::from_static("rust"),
            ));

            assert_eq!(
                sent_root_uri(with_root_uri(RootUri::Workspace), roots, trust).await,
                serde_json::Value::Null
            );
        }

        #[tokio::test]
        async fn test_root_uri_is_sent_in_an_untrusted_workspace_with_consent() {
            let dir = TempDir::new().unwrap();
            let roots = vec![canonical_root(&dir)];
            let trust = SpawnTrust::Untrusted(
                UntrustedVetting::new(
                    WorkspaceRoots::for_test(roots.clone(), vec![]),
                    ServerCommand::from_static("rust-analyzer"),
                    ServerId::from_static("rust"),
                )
                .with_root_consent(crate::config::RootConsent::Send),
            );
            let expected = try_path_to_uri(&roots[0]).unwrap();

            assert_eq!(
                sent_root_uri(with_root_uri(RootUri::PerRoot), roots, trust).await,
                serde_json::json!(expected.as_ref())
            );
        }

        /// #1144: an instance is rooted at its own root and told of the other
        /// roots assigned to it, and of no one else's.
        #[tokio::test]
        async fn test_an_instance_is_initialized_with_its_own_part_of_the_workspace() {
            let dirs: Vec<TempDir> = (0..3).map(|_| TempDir::new().unwrap()).collect();
            let roots: Vec<PathBuf> = dirs.iter().map(canonical_root).collect();
            // Roots 1 and 2 hold the project; root 0 falls to the first instance.
            let assignment = crate::config::RootAssignment::new(
                &roots,
                &[crate::config::RootIndex(1), crate::config::RootIndex(2)],
            )
            .unwrap();
            let first = crate::config::InstanceScope::all(assignment)
                .next()
                .unwrap();
            let mut server_config = with_root_uri(RootUri::PerRoot);
            server_config.client_file_watching = Some(crate::config::ClientFileWatching::Enabled);
            let config = ServerInitConfig::new(
                server_config,
                WorkspaceRoots::for_test(roots.clone(), vec![]),
                PositionEncodings::DEFAULT,
                std::sync::Arc::default(),
            )
            .with_instance(Some(first));
            let (client, mut server) = fake_lsp_client();
            let init_task = tokio::spawn({
                let config = config.clone();
                async move { LspServer::initialize(&client, &config).await }
            });

            let mut reader = BufReader::new(&mut server.write_stdout);
            let request = read_framed_message(&mut reader).await;
            write_success_response(
                &mut server.read_half_stdin,
                &request["id"].clone(),
                serde_json::json!({ "capabilities": {} }),
            )
            .await;
            init_task.await.unwrap().unwrap();

            let uri = |root: &PathBuf| try_path_to_uri(root).unwrap().as_ref().to_owned();
            let folders: Vec<&str> = request["params"]["workspaceFolders"]
                .as_array()
                .unwrap()
                .iter()
                .map(|folder| folder["uri"].as_str().unwrap())
                .collect();
            assert_eq!(folders, [uri(&roots[1]), uri(&roots[0])]);
            assert_eq!(request["params"]["rootUri"], uri(&roots[1]));

            #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
            {
                let registry = config
                    .with_watch_signal(WatchSignal::default())
                    .watch_registry_from(None)
                    .unwrap();
                registry
                    .register(Some(&serde_json::json!({"registrations": [{
                        "id": "a",
                        "method": "workspace/didChangeWatchedFiles",
                        "registerOptions": {"watchers": [{"globPattern": "**/*.php"}]},
                    }]})))
                    .unwrap();
                let watched = registry.snapshot();
                let matches = |root: &PathBuf| {
                    watched.matches(
                        &root.join("a.php"),
                        crate::lsp::watched_files::FileChangeKind::Changed,
                    )
                };
                assert!(matches(&roots[0]) && matches(&roots[1]));
                assert!(!matches(&roots[2]));
            }
        }

        #[tokio::test]
        async fn test_initialize_accepts_resolved_dot_workspace_root() {
            let temp_dir = TempDir::new().unwrap();
            let base = dunce::canonicalize(temp_dir.path()).unwrap();
            let workspace_roots =
                crate::bridge::WorkspaceRoots::from_paths_with(&[PathBuf::from(".")], || {
                    Ok(crate::bridge::ProcessCwd::new(base.clone(), None))
                })
                .unwrap()
                .canonical()
                .to_vec();
            assert_eq!(workspace_roots, vec![base.clone()]);

            let (client, mut server) = fake_lsp_client();
            let config = ServerInitConfig::new(
                LspServerConfig::rust_analyzer(),
                WorkspaceRoots::for_test(workspace_roots, vec![]),
                PositionEncodings::DEFAULT,
                std::sync::Arc::default(),
            );

            let init_task =
                tokio::spawn(async move { LspServer::initialize(&client, &config).await });

            let mut reader = BufReader::new(&mut server.write_stdout);
            let request = read_framed_message(&mut reader).await;
            let expected_uri = try_path_to_uri(&base).unwrap();
            assert_eq!(
                request["params"]["workspaceFolders"][0]["uri"],
                expected_uri.as_ref()
            );
            assert_eq!(request["params"]["rootUri"], expected_uri.as_ref());

            write_success_response(
                &mut server.read_half_stdin,
                &request["id"].clone(),
                serde_json::json!({ "capabilities": {} }),
            )
            .await;

            init_task.await.unwrap().unwrap();
        }
    }

    /// #691: an override spelled `Path` is the `PATH` the child sees on Windows,
    /// so resolution must read it too; elsewhere it is another variable.
    #[test]
    fn child_env_var_compares_names_as_the_host_does() {
        let parent = |_: &str| Some(std::ffi::OsString::from("/parent"));
        let on = |host| {
            let mut config = bare_server_config(HashMap::new());
            config.env = crate::config::ServerEnv::from_entries(
                [(
                    crate::config::EnvKey::from_static("Path"),
                    crate::config::EnvValue::from_static("/over"),
                )],
                host,
            )
            .unwrap();
            child_env_var(&config, "PATH", parent)
        };

        assert_eq!(on(HostOs::Windows), Some(std::ffi::OsString::from("/over")));
        assert_eq!(on(HostOs::Other), Some(std::ffi::OsString::from("/parent")));
    }

    /// Minimal [`LspServerConfig`] for `build_command` tests, where only
    /// `command`/`args`/`env` matter.
    fn bare_server_config(
        env: HashMap<crate::config::EnvKey, crate::config::EnvValue>,
    ) -> LspServerConfig {
        LspServerConfig {
            language_id: LanguageId::from_static("test"),
            command: ServerCommand::from_static("irrelevant-for-build-command").into(),
            args: crate::config::ServerArgs::default(),
            env: crate::config::ServerEnv::from_entries(env, HostOs::CURRENT).unwrap(),
            file_patterns: vec![],
            initialization_options: None,
            settings: None,
            timeout_seconds: TimeoutSecs::new(5).unwrap(),
            request_timeout_seconds: TimeoutSecs::new(5).unwrap(),
            heuristics: None,
            name: None,
            handles: None,
            indexing: crate::bridge::IndexingPolicy::Auto,
            start: crate::config::StartPolicy::Eager,
            idle_stop_seconds: None,
            client_file_watching: None,
            root_uri: RootUri::Workspace,
        }
    }

    fn argv(config: &LspServerConfig) -> Vec<String> {
        LspServer::build_command(config, &ChildWorkingDir::Inherit, |_: &str| None)
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn test_build_command_puts_user_args_first_then_clangd_defaults() {
        let mut config = bare_server_config(HashMap::new());
        config.command = ServerCommand::from_static("clangd").into();
        config.args =
            crate::config::ServerArgs::new(["--background-index", "--log=verbose"]).unwrap();

        let argv = argv(&config);

        assert_eq!(argv[..2], ["--background-index", "--log=verbose"]);
        assert_eq!(argv.len(), 5);
        assert!(argv[2].starts_with("--limit-references="));
        assert!(argv[3].starts_with("--limit-results="));
        assert!(argv[4].starts_with("--rename-file-limit="));
    }

    /// FR-004 and SC-007: an entry persisted with `args = []` gets the
    /// defaults, and the start, restart and respawn paths build one argv.
    #[tokio::test]
    async fn test_persisted_empty_args_clangd_gets_the_same_argv_on_every_launch_path() {
        let persisted: LspServerConfig = toml::from_str(
            r#"
language_id = "cpp"
command = "clangd"
args = []
"#,
        )
        .unwrap();
        let init = crate::test_lsp::init_config_for(persisted);

        let started = argv(init.server_config());
        let restarted = argv(init.clone().for_respawn().await.unwrap().server_config());
        let respawned = argv(init.for_respawn().await.unwrap().server_config());

        assert_eq!(started.len(), 4, "{started:?}");
        assert_eq!(started, restarted);
        assert_eq!(started, respawned);
    }

    /// #842: the types that wrap a server entry print no secret of it.
    #[tokio::test]
    async fn test_debug_of_every_config_wrapper_hides_the_entry_secrets() {
        let config: crate::config::ServerConfig = toml::from_str(
            r#"
[[lsp_servers]]
language_id = "python"
command = "pyright-langserver"
args = ["--stdio", "--api-key=ARGSECRET123"]
env = { API_TOKEN = "ENVSECRET123" }
initialization_options = { apiToken = "INITSECRET123" }
settings = { "tool.apiToken" = "SETTINGSSECRET123" }
"#,
        )
        .unwrap();
        let entry = config.lsp_servers[0].clone();
        let init = crate::test_lsp::init_config_for(entry);
        let vetted = init.for_respawn().await.unwrap();

        for printed in [
            format!("{config:?}"),
            format!("{init:?}"),
            format!("{vetted:?}"),
        ] {
            for needle in [
                "ARGSECRET123",
                "ENVSECRET123",
                "INITSECRET123",
                "SETTINGSSECRET123",
            ] {
                assert!(!printed.contains(needle), "{needle} leaked: {printed}");
            }
        }
    }

    #[test]
    fn test_build_command_adds_no_defaults_for_other_servers() {
        let mut config = bare_server_config(HashMap::new());
        config.args = crate::config::ServerArgs::new(["--stdio"]).unwrap();
        assert_eq!(argv(&config), ["--stdio"]);
    }

    /// Collects the env vars a `Command` would set, resolving `env_clear`
    /// removals (`None` values from `get_envs`) away so the map reflects
    /// what the child process would actually see.
    fn effective_envs(command: &Command) -> HashMap<String, String> {
        command
            .as_std()
            .get_envs()
            .filter_map(|(k, v)| {
                v.map(|v| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })
            })
            .collect()
    }

    /// Regression test for #236/#246: a spawned LSP server used to inherit
    /// mcpls's entire environment. `build_command` must only pass through
    /// `ENV_PASSTHROUGH` keys from `parent_env`, not arbitrary ones.
    #[test]
    fn test_build_command_excludes_non_allowlisted_parent_env_vars() {
        let config = bare_server_config(HashMap::new());
        let command =
            LspServer::build_command(&config, &ChildWorkingDir::Inherit, |key| match key {
                "PATH" => Some("/parent/bin".into()),
                "MCPLS_TEST_LEAK_CANARY" => Some("should-not-reach-child".into()),
                _ => None,
            });

        let envs = effective_envs(&command);

        assert!(
            !envs.contains_key("MCPLS_TEST_LEAK_CANARY"),
            "non-allowlisted parent env var leaked into child command: {envs:?}"
        );

        // The assertion above is provably vacuous on its own:
        // `Command::get_envs()` only reports explicit `.env()`/`.envs()`
        // modifications and is blind to whether `.env_clear()` was called,
        // and `build_command`'s passthrough loop never even queries
        // `parent_env` for a key outside `ENV_PASSTHROUGH`, so it would
        // pass unchanged even if `.env_clear()` were deleted from
        // `build_command` entirely. `std::process::Command`'s `Debug` impl
        // does encode clearing, prefixing the formatted command with
        // `env -i ` on Unix once `.env_clear()` has run; assert on that to
        // actually guard against the clear being removed.
        #[cfg(unix)]
        assert!(
            format!("{:?}", command.as_std()).starts_with("env -i "),
            "build_command must call .env_clear() so the child doesn't inherit the full parent environment"
        );
    }

    /// Regression test for #236/#246: allowlisted vars present in the parent
    /// (e.g. `PATH`) must still reach the child.
    #[test]
    fn test_build_command_passes_through_allowlisted_env_vars() {
        let config = bare_server_config(HashMap::new());
        let command = LspServer::build_command(&config, &ChildWorkingDir::Inherit, |key| {
            (key == "PATH").then(|| "/parent/bin".into())
        });

        let envs = effective_envs(&command);

        assert_eq!(envs.get("PATH"), Some(&"/parent/bin".to_string()));
    }

    #[test]
    fn test_build_command_inherits_working_dir_unless_fixed() {
        let config = bare_server_config(HashMap::new());
        let inherited = LspServer::build_command(&config, &ChildWorkingDir::Inherit, |_| None);
        assert_eq!(inherited.as_std().get_current_dir(), None);

        let dir = PathBuf::from("/fixed/dir");
        let fixed =
            LspServer::build_command(&config, &ChildWorkingDir::Fixed(dir.clone()), |_| None);
        assert_eq!(fixed.as_std().get_current_dir(), Some(dir.as_path()));
    }

    #[test]
    fn test_server_init_config_defaults_to_inherited_working_dir() {
        let config = ServerInitConfig::new(
            LspServerConfig::rust_analyzer(),
            WorkspaceRoots::default(),
            PositionEncodings::DEFAULT,
            std::sync::Arc::default(),
        );
        assert_eq!(config.child_working_dir(), &ChildWorkingDir::Inherit);
        let fixed = config.with_child_working_dir(ChildWorkingDir::Fixed(PathBuf::from("/x")));
        assert_eq!(
            fixed.child_working_dir(),
            &ChildWorkingDir::Fixed(PathBuf::from("/x"))
        );
    }

    #[tokio::test]
    async fn test_for_respawn_keeps_the_config_and_pinned_tsserver() {
        let mut server_config = LspServerConfig::typescript();
        server_config.initialization_options =
            Some(serde_json::json!({"tsserver": {"path": "/pin/tsserver.js"}}).into());
        let config = ServerInitConfig::new(
            server_config,
            WorkspaceRoots::default(),
            PositionEncodings::DEFAULT,
            std::sync::Arc::default(),
        );
        assert_eq!(
            config.pinned_tsserver(),
            Some(PathBuf::from("/pin/tsserver.js"))
        );

        let respawn = config.for_respawn().await.unwrap();
        assert_eq!(
            respawn.server_config().initialization_options,
            config.server_config().initialization_options
        );
        assert_eq!(respawn.pinned_tsserver(), config.pinned_tsserver());
    }

    /// An auto-pinned server is re-planned on the blocking pool and the result
    /// keeps the entry's identity; a pin that no longer resolves is dropped.
    #[tokio::test]
    async fn test_for_respawn_replans_an_auto_pinned_server_off_the_runtime() {
        let mut server_config = LspServerConfig::typescript();
        server_config.initialization_options =
            Some(serde_json::json!({"tsserver": {"path": "/mcpls-test/stale/tsserver.js"}}).into());
        let config = ServerInitConfig::new(
            server_config,
            WorkspaceRoots::default(),
            PositionEncodings::DEFAULT,
            std::sync::Arc::default(),
        )
        .with_auto_pin(PathBuf::from("/mcpls-test/stale/tsserver.js"));

        let respawn = config.for_respawn().await.unwrap();

        assert_eq!(respawn.server_config().id(), config.server_config().id());
        assert_ne!(respawn.pinned_tsserver(), config.pinned_tsserver());
    }

    /// An untrusted server with `tool`, a file inside its boundary that is not
    /// executable yet, as its only argument.
    fn untrusted_init_naming_a_tool_argument() -> (tempfile::TempDir, PathBuf, ServerInitConfig) {
        let dir = tempfile::TempDir::new().unwrap();
        let workspace = dunce::canonicalize(dir.path()).unwrap();
        let tool = workspace.join("tool");
        std::fs::write(&tool, "").unwrap();
        let roots = WorkspaceRoots::from_paths(std::slice::from_ref(&workspace)).unwrap();
        let mut server_config = LspServerConfig::rust_analyzer();
        server_config.command = ServerCommand::from_static("mcpls-test-no-such-server").into();
        server_config.args =
            crate::config::ServerArgs::new([tool.to_string_lossy().into_owned()]).unwrap();
        let command = server_config.command.server_command().clone();
        let init = ServerInitConfig::new(
            server_config,
            roots.clone(),
            PositionEncodings::DEFAULT,
            std::sync::Arc::default(),
        )
        .with_trust(SpawnTrust::Untrusted(UntrustedVetting::new(
            roots,
            command,
            crate::config::ServerId::from_static("rust"),
        )));
        (dir, tool, init)
    }

    /// Makes the file `tool` something the host would start.
    fn become_executable(tool: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        #[cfg(windows)]
        std::fs::write(tool.with_added_extension("exe"), "").unwrap();
    }

    fn refused_argument(error: &Error) -> bool {
        matches!(
            error,
            Error::ServerFailedToStart(failure) if matches!(
                failure.reason,
                StartupFailure::RefusedUntrustedWorkspace(
                    UntrustedRefusal::WorkspaceExecutableArgument { index: 0, .. }
                )
            )
        )
    }

    /// Regression test for #736: the backstop runs again at spawn time.
    #[tokio::test]
    async fn test_spawn_refuses_an_argument_that_became_executable_after_planning() {
        let (_dir, tool, init) = untrusted_init_naming_a_tool_argument();
        init.vet_arguments().unwrap();

        become_executable(&tool);

        let Err(error) = LspServer::spawn(init).await else {
            panic!("the spawn must be refused");
        };
        assert!(refused_argument(&error), "{error:?}");
    }

    /// Regression test for #736: a respawn plan is a complete dry run.
    #[tokio::test]
    async fn test_for_respawn_refuses_an_argument_that_became_executable_after_planning() {
        let (_dir, tool, init) = untrusted_init_naming_a_tool_argument();
        let unchanged = init.for_respawn().await.unwrap();
        assert_eq!(unchanged.server_config().args, init.server_config().args);

        become_executable(&tool);

        let Err(error) = init.for_respawn().await else {
            panic!("the respawn plan must be refused");
        };
        assert!(refused_argument(&error), "{error:?}");
    }

    #[tokio::test]
    async fn test_a_trusted_config_is_never_vetted_at_spawn_time() {
        let (_dir, tool, init) = untrusted_init_naming_a_tool_argument();
        let trusted = ServerInitConfig::new(
            init.server_config().clone(),
            init.workspace_roots().clone(),
            PositionEncodings::DEFAULT,
            std::sync::Arc::default(),
        );
        become_executable(&tool);

        trusted.vet_arguments().unwrap();
        trusted.vet_arguments_off_runtime().await.unwrap();
        trusted.for_respawn().await.unwrap();
    }

    /// The `shutdown` result is `null` by the specification; a server that
    /// answers with another value still gets the `exit` that follows.
    #[tokio::test(start_paused = true)]
    async fn test_terminate_sends_exit_after_a_shutdown_answer_that_is_not_null() {
        use tokio::io::BufReader;

        use crate::test_lsp::{fake_lsp_client, read_framed_message, write_response};

        let (client, mut fake) = fake_lsp_client();
        let mut server = LspServer {
            client,
            capabilities: lsp_types::ServerCapabilities::default(),
            position_encoding: PositionEncodingKind::UTF8,
            child: None,
            init_config: crate::test_lsp::init_config_for(LspServerConfig::rust_analyzer()),
        };
        let terminating = tokio::spawn(async move {
            server
                .terminate(SHUTDOWN_TIMEOUT, ExitGrace::WithinBudget)
                .await
        });
        let mut wire = BufReader::new(&mut fake.write_stdout);

        let request = read_framed_message(&mut wire).await;
        assert_eq!(request["method"], "shutdown");
        write_response(
            &mut fake.read_half_stdin,
            &request["id"],
            serde_json::json!({}),
        )
        .await;
        let exit = read_framed_message(&mut wire).await;

        assert_eq!(exit["method"], "exit");
        assert_matches!(terminating.await.unwrap(), Ok(()));
    }

    /// Regression test for #247: `LspServerConfig::env` entries must reach
    /// the spawned child (previously dead configuration).
    #[test]
    fn test_build_command_includes_configured_env_vars() {
        let mut env = HashMap::new();
        env.insert(
            crate::config::EnvKey::from_static("MCPLS_TEST_CONFIGURED"),
            crate::config::EnvValue::from_static("from-server-config"),
        );
        let config = bare_server_config(env);
        let command = LspServer::build_command(&config, &ChildWorkingDir::Inherit, |_| None);

        let envs = effective_envs(&command);

        assert_eq!(
            envs.get("MCPLS_TEST_CONFIGURED"),
            Some(&"from-server-config".to_string())
        );
    }

    /// Regression test for #247: a `LspServerConfig::env` entry must be able
    /// to override an allowlisted passthrough value, since `config.env` is
    /// applied after the passthrough loop in `build_command`.
    #[test]
    fn test_build_command_configured_env_overrides_allowlisted_var() {
        let mut env = HashMap::new();
        env.insert(
            crate::config::EnvKey::from_static("PATH"),
            crate::config::EnvValue::from_static("/configured/override/path"),
        );
        let config = bare_server_config(env);
        let command = LspServer::build_command(&config, &ChildWorkingDir::Inherit, |key| {
            (key == "PATH").then(|| "/parent/bin".into())
        });

        let envs = effective_envs(&command);

        assert_eq!(
            envs.get("PATH"),
            Some(&"/configured/override/path".to_string())
        );
    }

    /// #174 section 8 regression: the diagnostics route must be read from the
    /// router as re-derived after the explicit diagnostics server failed, not
    /// from the configured one. A narrow "diagnostics-only" server
    /// (`pyright-diag`) fails to start, leaving only a catch-all (`pylsp`);
    /// resolving `Diagnostics` against the configured router would name the
    /// dead `pyright-diag` and silence diagnostics for `python`.
    #[tokio::test]
    async fn test_settling_dead_diagnostics_server_hands_the_route_to_the_catch_all() {
        use crate::bridge::Translator;
        use crate::config::{ServerId, ToolKind, ToolRouter};

        let pylsp_id = ServerId::from_static("pylsp");
        let configs = vec![
            LspServerConfig {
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
                name: Some(ServerId::from_static("pyright-diag")),
                handles: Some(ToolSet::new(vec![ToolKind::Diagnostics]).unwrap()),
                indexing: crate::bridge::IndexingPolicy::Auto,
                start: crate::config::StartPolicy::Eager,
                idle_stop_seconds: None,
                client_file_watching: None,
                root_uri: RootUri::Workspace,
            },
            LspServerConfig {
                language_id: LanguageId::from_static("python"),
                command: ServerCommand::from_static("pylsp").into(),
                args: crate::config::ServerArgs::default(),
                env: crate::config::ServerEnv::default(),
                file_patterns: vec![],
                initialization_options: None,
                settings: None,
                timeout_seconds: TimeoutSecs::new(30).unwrap(),
                request_timeout_seconds: TimeoutSecs::new(30).unwrap(),
                heuristics: None,
                name: Some(ServerId::from_static("pylsp")),
                handles: None,
                indexing: crate::bridge::IndexingPolicy::Auto,
                start: crate::config::StartPolicy::Eager,
                idle_stop_seconds: None,
                client_file_watching: None,
                root_uri: RootUri::Workspace,
            },
        ];
        let router = ToolRouter::from_configs(&configs).unwrap();
        let translator = Translator::builder().with_router(router).build();
        translator.set_expected_servers(
            [ServerId::from_static("pyright-diag"), pylsp_id.clone()]
                .into_iter()
                .collect(),
        );

        translator.settle_failed(&ServerSpawnFailure {
            server_id: ServerId::from_static("pyright-diag"),
            language_id: LanguageId::from_static("python"),
            command: ServerCommand::from_static("pyright-langserver"),
            reason: StartupFailure::InitTaskPanicked,
        });
        translator.settle_started(fake_lsp_server_with_config(configs[1].clone()));

        assert_eq!(
            translator.diagnostics_role(&LanguageId::from_static("python"), &pylsp_id),
            DiagnosticsRole::Authoritative,
            "pylsp must inherit the diagnostics route once pyright-diag is known dead"
        );
    }
}
