//! Starting a server on the first request that needs it, and stopping an idle
//! one.
//!
//! A server in either transition is held by a [`TransitionGuard`], which
//! leaves its slot running or dormant on every exit path, so a panic or an
//! aborted task can never strand it.

use std::mem::DropGuard;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};
use tracing::{debug, error, warn};

use super::Translator;
use super::respawn::{BackoffPolicy, RespawnConfig, SyncHistoryReset};
use super::restart::{
    NotificationRouting, PushDelivery, RESTART_EXIT_GRACE, RESTART_HANDSHAKE_BUDGET,
    reset_server_cache,
};
use super::servers::{
    BeginStart, DormantCause, IdleState, Stopping, TransitionKind, TransitionState,
};
use crate::bridge::indexing::IndexingReset;
use crate::config::{LanguageId, ServerId};
use crate::error::{
    Error, ErrorChain, OnDemandFailure, Result, ServerSpawnFailure, StartupFailure,
};
use crate::lsp::{ExitGrace, ServerInitConfig};
use crate::util::{catch_panic, deadline_after, lock_std};

/// Longest shutdown waits for starts and stops in flight before aborting them.
const TRANSITION_GRACE: Duration = crate::lsp::SHUTDOWN_TIMEOUT;

/// What a transition leaves behind unless it is finished.
struct Transition {
    translator: Arc<Translator>,
    id: ServerId,
    kind: TransitionKind,
    sender: watch::Sender<TransitionState>,
}

impl Transition {
    fn restore(&self) {
        let cause = match self.kind {
            TransitionKind::Starting => DormantCause::NotStarted,
            TransitionKind::Stopping => DormantCause::IdleStopped,
        };
        lock_std(&self.translator.servers).restore_dormant(&self.id, cause);
    }

    /// Runs when the guard drops unfinished; waiters see the sender close and
    /// report the start as failed.
    fn abandon(self) {
        self.restore();
        if self.kind == TransitionKind::Starting {
            self.translator.record_respawn_failure(&self.id);
        }
    }
}

/// Holds a slot in transition until the transition decides its state.
struct TransitionGuard(DropGuard<Transition, fn(Transition)>);

impl TransitionGuard {
    fn new(
        translator: Arc<Translator>,
        id: ServerId,
        kind: TransitionKind,
        sender: watch::Sender<TransitionState>,
    ) -> Self {
        Self(DropGuard::new(
            Transition {
                translator,
                id,
                kind,
                sender,
            },
            Transition::abandon,
        ))
    }

    /// Ends the transition with `state`, whose slot is already settled.
    fn finish(self, state: TransitionState) {
        let transition = DropGuard::dismiss(self.0);
        // No waiter is not an error.
        transition.sender.send_replace(state);
    }

    fn restore(&self) {
        self.0.restore();
    }
}

impl Translator {
    /// Registers `config` as a server that starts on demand.
    pub(crate) async fn register_dormant(&self, config: ServerInitConfig) {
        let id = config.server_config().id();
        if let Some(cache) = &self.notification_cache {
            cache
                .lock()
                .await
                .set_indexing_policy(id.clone(), config.server_config().indexing);
        }
        lock_std(&self.servers).register_dormant(id, config);
        self.rebind_router_to_settled();
    }

    /// When a request that starts a server gives up waiting for it.
    pub(super) fn on_demand_deadline(&self) -> Instant {
        deadline_after(Instant::now(), self.indexing_ready_timeout)
    }

    /// Starts the dormant server `id`, or waits for the start or stop in
    /// flight, up to `deadline`.
    ///
    /// Concurrent callers share one spawn. A start still running at the
    /// deadline goes on.
    ///
    /// # Errors
    ///
    /// [`Error::ServerInitializing`] while initialization has not finished or
    /// at the deadline, [`Error::ServerUnavailable`] within the backoff of an
    /// earlier failure when `backoff` honours it, and [`Error::ServerFailedToStart`] when this start
    /// failed.
    pub(super) async fn start_on_demand(
        &self,
        id: &ServerId,
        deadline: Instant,
        backoff: BackoffPolicy,
    ) -> Result<()> {
        let initializing = || Error::ServerInitializing {
            server_id: id.clone(),
        };
        loop {
            let Some(mut done) = self.begin_start(id, backoff)? else {
                return Ok(());
            };
            let waited = timeout_at(
                deadline,
                done.wait_for(|state| !matches!(state, TransitionState::InProgress)),
            )
            .await
            .map(|state| state.map(|state| state.clone()));
            match waited {
                Err(_) => return Err(initializing()),
                Ok(Err(_closed)) => {
                    return Err(self.failed_to_start(
                        id,
                        StartupFailure::OnDemandStartFailed(OnDemandFailure::Ended),
                    ));
                }
                Ok(Ok(TransitionState::Started)) => return Ok(()),
                Ok(Ok(TransitionState::Failed(failure))) => {
                    return Err(Error::ServerFailedToStart(failure));
                }
                // Stopped: start it again.
                Ok(Ok(TransitionState::Stopped | TransitionState::InProgress)) => {}
            }
        }
    }

    fn failed_to_start(&self, id: &ServerId, reason: StartupFailure) -> Error {
        let spawn_config = lock_std(&self.servers).dormant_config(id);
        spawn_config.map_or_else(
            || Error::ServerInitializing {
                server_id: id.clone(),
            },
            |config| Error::ServerFailedToStart(Box::new(spawn_failure(&config, reason))),
        )
    }

    /// The transition to wait on, or `None` when the server runs; starts one
    /// when the server is dormant.
    fn begin_start(
        &self,
        id: &ServerId,
        backoff: BackoffPolicy,
    ) -> Result<Option<watch::Receiver<TransitionState>>> {
        let initializing = || Error::ServerInitializing {
            server_id: id.clone(),
        };
        if self.is_shutting_down() {
            return Err(initializing());
        }
        // Before the slot changes: without wiring the server could not push.
        let Some(wiring) = self.wiring.clone() else {
            return Err(self.failed_to_start(
                id,
                StartupFailure::OnDemandStartFailed(OnDemandFailure::NotWired),
            ));
        };
        // Only empty while the translator is being dropped.
        let Some(myself) = self.myself.upgrade() else {
            return Err(initializing());
        };
        if backoff == BackoffPolicy::Honor
            && lock_std(&self.servers).idle_state(id) == Some(IdleState::Dormant)
        {
            self.reconcile_respawn_stability(id);
            if let Some(retry_in) = self.respawn_backoff_remaining(id) {
                return Err(Error::ServerUnavailable {
                    server_id: id.clone(),
                    retry_in,
                });
            }
        }
        let begun = lock_std(&self.servers).begin_start(id);
        match begun {
            BeginStart::Running => Ok(None),
            BeginStart::Wait(done) => Ok(Some(done)),
            BeginStart::Failed(failure) => Err(Error::ServerFailedToStart(failure)),
            BeginStart::Unavailable => Err(initializing()),
            BeginStart::Spawn { init, sender, done } => {
                let guard = TransitionGuard::new(
                    Arc::clone(&myself),
                    id.clone(),
                    TransitionKind::Starting,
                    sender,
                );
                let aborted = self.abort_transitions.clone();
                let id = id.clone();
                self.transitions.spawn(async move {
                    let run = myself.run_start(id, *init, wiring.as_ref(), guard);
                    tokio::select! {
                        () = aborted.cancelled() => {}
                        panicked = catch_panic(run) => {
                            if let Err(panicked) = panicked {
                                error!(panic = %panicked.message(), "on-demand start panicked");
                            }
                        }
                    }
                });
                Ok(Some(done))
            }
        }
    }

    async fn run_start(
        &self,
        id: ServerId,
        init: ServerInitConfig,
        wiring: &dyn super::restart::NotificationWiring,
        guard: TransitionGuard,
    ) {
        let lock = self.respawn_lock(&id);
        let _serialized = lock.lock().await;
        let failure_config = init.clone();
        let started = self
            .respawn_locked(
                &id,
                RespawnConfig::Unvetted(init),
                BackoffPolicy::Bypass,
                NotificationRouting::Pump(wiring),
                SyncHistoryReset::Keep,
            )
            .await;
        match started {
            Ok(()) if self.is_shutting_down() => {
                self.discard_registered(&id).await;
                guard.finish(TransitionState::Stopped);
            }
            Ok(()) => guard.finish(TransitionState::Started),
            Err(error) => {
                warn!(%id, error = %ErrorChain(&error), "on-demand start failed");
                lock_std(&self.servers).restore_dormant(&id, DormantCause::NotStarted);
                let failure = spawn_failure(
                    &failure_config,
                    StartupFailure::OnDemandStartFailed(OnDemandFailure::Failed(Arc::new(error))),
                );
                guard.finish(TransitionState::Failed(Box::new(failure)));
            }
        }
    }

    /// Stops every running server that has been idle longer than its
    /// `idle_stop_seconds`, returning those stopped once they are.
    ///
    /// A server with a request in progress, a lease, or a respawn or restart
    /// in flight is left alone.
    pub(crate) async fn stop_idle_servers(&self) -> Vec<ServerId> {
        if self.is_shutting_down() {
            return Vec::new();
        }
        let Some(myself) = self.myself.upgrade() else {
            return Vec::new();
        };
        let candidates = lock_std(&self.servers).begin_stops(is_past_idle_bound);
        let mut stops = Vec::with_capacity(candidates.len());
        for (id, stopping) in candidates {
            let translator = Arc::clone(&myself);
            let aborted = self.abort_transitions.clone();
            let stopped = id.clone();
            let task = self.transitions.spawn(async move {
                let Stopping {
                    server,
                    init,
                    sender,
                } = stopping;
                let guard = TransitionGuard::new(
                    Arc::clone(&translator),
                    id.clone(),
                    TransitionKind::Stopping,
                    sender,
                );
                let run = translator.run_stop(&id, server, &init.server_config().language_id);
                tokio::select! {
                    () = aborted.cancelled() => return,
                    () = run => {}
                }
                guard.restore();
                guard.finish(TransitionState::Stopped);
            });
            stops.push((stopped, task));
        }
        let mut done = Vec::with_capacity(stops.len());
        for (id, task) in stops {
            match task.await {
                Ok(()) => done.push(id),
                Err(failed) => debug!(%id, error = %failed, "idle stop did not finish"),
            }
        }
        done
    }

    async fn run_stop(
        &self,
        id: &ServerId,
        mut server: crate::lsp::LspServer,
        language_id: &LanguageId,
    ) {
        debug!(%id, "stopping an idle LSP server");
        server.client().mark_restarted(id.clone());
        if let Err(error) = server
            .terminate(
                RESTART_HANDSHAKE_BUDGET,
                ExitGrace::IfAnswered(RESTART_EXIT_GRACE),
            )
            .await
        {
            warn!(%id, error = %ErrorChain(&error), "idle LSP server did not stop cleanly");
        }
        drop(server);
        if let Some(pump) = self.take_notification_task(id) {
            pump.abort();
            tokio::task::yield_now().await;
        }
        // The caller tells the subscribers, once for every file of the server.
        if let Some(cache) = &self.notification_cache {
            let mut cache = cache.lock().await;
            reset_server_cache(
                &mut cache,
                id,
                IndexingReset::Forget,
                self.diagnostics_role(language_id, id),
                PushDelivery::Live,
            );
        }
        self.document_tracker.forget_server(id);
    }

    /// Waits for the starts and stops in flight, aborting what outlives the
    /// grace; their guards leave the slots dormant.
    pub(super) async fn finish_transitions(&self) {
        self.transitions.close();
        if tokio::time::timeout(TRANSITION_GRACE, self.transitions.wait())
            .await
            .is_err()
        {
            warn!("aborting server starts and stops still in flight");
            self.abort_transitions.cancel();
            self.transitions.wait().await;
        }
    }
}

/// Whether `server` has been idle longer than its `idle_stop_seconds`.
fn is_past_idle_bound(server: &crate::lsp::LspServer) -> bool {
    let config = server.init_config().server_config();
    config.idle_stop_seconds.is_some_and(|bound| {
        server
            .client()
            .idle_for()
            .is_some_and(|idle| idle >= bound.as_duration())
    })
}

fn spawn_failure(config: &ServerInitConfig, reason: StartupFailure) -> ServerSpawnFailure {
    let server = config.server_config();
    ServerSpawnFailure {
        server_id: server.id(),
        language_id: server.language_id.clone(),
        command: server.command.server_command().clone(),
        reason,
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::future::BoxFuture;
    use tokio::task::AbortHandle;

    use super::*;
    use crate::bridge::translator::TranslatorBuilder;
    use crate::bridge::{
        DiagnosticsKey, DiagnosticsRole, NotificationReceivers, NotificationWiring, RestartFailure,
        RestartOutcome, RestartTarget, ServerIds,
    };
    use crate::config::{
        FileExtension, IdleStopSecs, InstanceScope, LspServerConfig, PositionEncodings,
        RootAssignment, ServerCommand, StartPolicy, ToolRouter,
    };
    use crate::lsp::fake_lsp_server_with_config;

    #[derive(Debug, Default)]
    struct NoopWiring {
        announced: Arc<AtomicUsize>,
    }

    impl NotificationWiring for NoopWiring {
        fn spawn_pump(
            &self,
            _id: ServerId,
            _receivers: NotificationReceivers,
            _role: DiagnosticsRole,
        ) -> AbortHandle {
            tokio::spawn(async {}).abort_handle()
        }

        fn publish_invalidated<'a>(&'a self, _cleared: &'a [DiagnosticsKey]) -> BoxFuture<'a, ()> {
            self.announced.fetch_add(1, Ordering::AcqRel);
            Box::pin(async {})
        }

        fn publish_changed<'a>(&'a self, _file: &'a lsp_types::Uri) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
    }

    /// A server whose command does not exist, so a start fails.
    fn unstartable() -> LspServerConfig {
        let mut config = LspServerConfig::rust_analyzer();
        config.command = ServerCommand::from_static("mcpls-no-such-server").into();
        config.start = StartPolicy::OnDemand;
        config.idle_stop_seconds = Some(IdleStopSecs::new(60).unwrap());
        config
    }

    fn translator(wired: bool) -> Arc<Translator> {
        let builder = Translator::builder();
        if wired {
            builder.with_notification_wiring(Arc::new(NoopWiring::default()))
        } else {
            builder
        }
        .build()
    }

    async fn dormant(translator: &Translator) -> ServerId {
        let config = ServerInitConfig::new(
            unstartable(),
            crate::bridge::WorkspaceRoots::default(),
            PositionEncodings::DEFAULT,
            Arc::default(),
        );
        let id = config.server_config().id();
        translator.register_dormant(config).await;
        id
    }

    fn idle_state(translator: &Translator, id: &ServerId) -> Option<IdleState> {
        lock_std(&translator.servers).idle_state(id)
    }

    fn far() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    #[tokio::test]
    async fn without_wiring_a_call_fails_as_not_wired_and_the_server_stays_dormant() {
        let translator = translator(false);
        let id = dormant(&translator).await;

        let error = translator
            .start_on_demand(&id, far(), BackoffPolicy::Honor)
            .await
            .unwrap_err();

        assert_matches!(
            error,
            Error::ServerFailedToStart(failure)
                if matches!(
                    failure.reason,
                    StartupFailure::OnDemandStartFailed(OnDemandFailure::NotWired)
                )
        );
        assert_eq!(idle_state(&translator, &id), Some(IdleState::Dormant));
    }

    #[tokio::test]
    async fn a_failed_start_leaves_the_server_dormant_and_backed_off() {
        let translator = translator(true);
        let id = dormant(&translator).await;

        let first = translator
            .start_on_demand(&id, far(), BackoffPolicy::Honor)
            .await
            .unwrap_err();
        let second = translator
            .start_on_demand(&id, far(), BackoffPolicy::Honor)
            .await
            .unwrap_err();

        assert!(first.to_string().contains("failed to start"), "{first}");
        assert!(
            !first.to_string().contains("not retried"),
            "on-demand starts are retried: {first}"
        );
        assert_matches!(second, Error::ServerUnavailable { .. });
        assert_eq!(idle_state(&translator, &id), Some(IdleState::Dormant));
    }

    #[tokio::test]
    async fn a_start_that_ends_without_a_result_closes_its_waiters_and_restores_the_slot() {
        let translator = translator(true);
        let id = dormant(&translator).await;
        let BeginStart::Spawn {
            sender, mut done, ..
        } = lock_std(&translator.servers).begin_start(&id)
        else {
            panic!("a dormant server starts");
        };

        drop(TransitionGuard::new(
            Arc::clone(&translator),
            id.clone(),
            TransitionKind::Starting,
            sender,
        ));

        assert!(done.wait_for(|_| false).await.is_err());
        assert_eq!(idle_state(&translator, &id), Some(IdleState::Dormant));
        assert!(translator.respawn_backoff_remaining(&id).is_some());
    }

    #[tokio::test]
    async fn a_finished_transition_publishes_its_state_and_leaves_the_slot_alone() {
        let translator = translator(true);
        let id = dormant(&translator).await;
        let BeginStart::Spawn { sender, done, .. } = lock_std(&translator.servers).begin_start(&id)
        else {
            panic!("a dormant server starts");
        };

        TransitionGuard::new(
            Arc::clone(&translator),
            id.clone(),
            TransitionKind::Starting,
            sender,
        )
        .finish(TransitionState::Started);

        assert_matches!(*done.borrow(), TransitionState::Started);
        assert_eq!(idle_state(&translator, &id), Some(IdleState::Starting));
        assert!(translator.respawn_backoff_remaining(&id).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_start_that_finishes_after_shutdown_began_discards_its_server() {
        let dir = tempfile::tempdir().unwrap();
        let (announce, release) = (dir.path().join("started"), dir.path().join("release"));
        let init = crate::test_lsp::sh_script_init_config(
            dir.path(),
            &crate::test_lsp::answer_initialize_script(Some(&announce), Some(&release)),
        );
        let translator = translator(true);
        let id = init.server_config().id();
        translator.register_dormant(init).await;
        let starting = translator
            .start_on_demand(&id, Instant::now(), BackoffPolicy::Honor)
            .await;
        assert_matches!(starting, Err(Error::ServerInitializing { .. }));
        while !announce.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        translator.begin_shutdown();
        std::fs::write(&release, "").unwrap();
        translator.finish_transitions().await;

        assert_eq!(translator.registered_server_count(), 0);
    }

    fn idle_server(translator: &Translator) -> ServerId {
        let server = fake_lsp_server_with_config(unstartable());
        let id = server.init_config().server_config().id();
        translator.register_server_complete(server);
        id
    }

    #[tokio::test(start_paused = true)]
    async fn a_lease_or_a_respawn_in_flight_prevents_an_idle_stop() {
        let wiring = NoopWiring::default();
        let announced = Arc::clone(&wiring.announced);
        let translator = Translator::builder()
            .with_notification_wiring(Arc::new(wiring))
            .build();
        let id = idle_server(&translator);
        assert_eq!(translator.stop_idle_servers().await.len(), 0);
        tokio::time::advance(Duration::from_secs(61)).await;

        let leased = lock_std(&translator.servers).lease(&id);
        assert_eq!(translator.stop_idle_servers().await.len(), 0);
        drop(leased);

        let respawning = translator.respawn_lock(&id);
        let held = respawning.lock().await;
        assert_eq!(translator.stop_idle_servers().await.len(), 0);
        drop(held);

        assert_eq!(
            translator.stop_idle_servers().await,
            std::slice::from_ref(&id)
        );
        // `runtime::idle_stop` announces a stop; the translator would double it.
        assert_eq!(announced.load(Ordering::Acquire), 0);
        assert_eq!(idle_state(&translator, &id), Some(IdleState::Dormant));
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_during_a_stop_waits_for_it_and_then_starts_the_server() {
        let translator = translator(true);
        let id = idle_server(&translator);
        tokio::time::advance(Duration::from_secs(61)).await;
        let stop = lock_std(&translator.servers)
            .begin_stops(is_past_idle_bound)
            .pop()
            .map(|(_, stopping)| stopping)
            .unwrap();
        assert_eq!(idle_state(&translator, &id), Some(IdleState::Stopping));
        let guard = TransitionGuard::new(
            Arc::clone(&translator),
            id.clone(),
            TransitionKind::Stopping,
            stop.sender,
        );
        let caller = {
            let (translator, id) = (Arc::clone(&translator), id.clone());
            tokio::spawn(async move {
                translator
                    .start_on_demand(&id, far(), BackoffPolicy::Honor)
                    .await
            })
        };
        tokio::task::yield_now().await;
        assert!(!caller.is_finished());

        guard.restore();
        guard.finish(TransitionState::Stopped);

        // The start that follows fails: the command does not exist.
        let error = caller.await.unwrap().unwrap_err();
        assert!(error.to_string().contains("failed to start"), "{error}");
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_during_a_stop_waits_for_it() {
        let translator = translator(true);
        let id = idle_server(&translator);
        tokio::time::advance(Duration::from_secs(61)).await;
        let stopper = {
            let translator = Arc::clone(&translator);
            tokio::spawn(async move { translator.stop_idle_servers().await })
        };
        tokio::task::yield_now().await;

        translator.shutdown_servers().await;

        assert_eq!(translator.registered_server_count(), 0);
        assert_ne!(idle_state(&translator, &id), Some(IdleState::Stopping));
        stopper.await.unwrap();
    }

    /// A server that never answers `initialize` is aborted after the grace,
    /// which kills its process.
    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_during_a_start_leaves_the_server_dormant() {
        let translator = translator(true);
        let mut config = unstartable();
        config.command = ServerCommand::from_static("sleep").into();
        config.args = crate::config::ServerArgs::from_static(&["60"]);
        let init = ServerInitConfig::new(
            config,
            crate::bridge::WorkspaceRoots::default(),
            PositionEncodings::DEFAULT,
            Arc::default(),
        );
        let id = init.server_config().id();
        translator.register_dormant(init).await;
        let starting = translator
            .start_on_demand(&id, Instant::now(), BackoffPolicy::Honor)
            .await;
        assert_matches!(starting, Err(Error::ServerInitializing { .. }));

        translator.shutdown_servers().await;

        assert_eq!(translator.registered_server_count(), 0);
        assert_eq!(idle_state(&translator, &id), Some(IdleState::Dormant));
    }

    fn restart_of(id: &ServerId) -> RestartTarget {
        RestartTarget::Servers(ServerIds::try_new(vec![id.clone()]).unwrap())
    }

    async fn restart(translator: &Translator, id: &ServerId) -> RestartOutcome {
        let result = translator.restart_servers(restart_of(id)).await.unwrap();
        result.servers[0].outcome.clone()
    }

    /// mcp/008 FR-008: a manual restart ignores the crash-loop backoff and is
    /// throttled by its own cooldown instead.
    #[tokio::test]
    async fn a_named_restart_of_a_dormant_server_ignores_the_backoff() {
        let translator = translator(true);
        let id = dormant(&translator).await;
        translator
            .start_on_demand(&id, far(), BackoffPolicy::Honor)
            .await
            .unwrap_err();

        let first = restart(&translator, &id).await;
        let second = restart(&translator, &id).await;

        assert_matches!(
            first,
            RestartOutcome::Failed {
                reason: RestartFailure::SpawnFailed { .. }
            }
        );
        assert_matches!(second, RestartOutcome::Throttled { .. });
    }

    #[tokio::test]
    async fn a_dormant_route_reads_as_not_started_and_never_as_failed() {
        let translator = Translator::builder()
            .with_extensions(HashMap::from([(
                FileExtension::from_static("rs"),
                LanguageId::from_static("rust"),
            )]))
            .with_router(ToolRouter::from_configs([&unstartable()]).unwrap())
            .build();
        dormant(&translator).await;

        let route = translator.diagnostics_route_for_path(std::path::Path::new("/ws/main.rs"));

        assert!(route.server_id().is_some());
        assert!(!route.is_failed());
        let error = route.into_read_result().unwrap_err();
        let crate::error::McpErrorKind::Retryable(data) = error.mcp_error_kind() else {
            panic!("retryable: {error}");
        };
        assert_eq!(data.code(), crate::error::SERVER_NOT_STARTED_ERROR_CODE);
        assert!(error.to_string().contains("starts on demand"), "{error}");
    }

    async fn instances(configs: Vec<ServerInitConfig>) -> Arc<Translator> {
        instances_on(Translator::builder(), configs).await
    }

    /// Builds a translator whose servers are the instances of the split entry
    /// `rust`, and registers each as dormant.
    async fn instances_on(
        builder: TranslatorBuilder,
        configs: Vec<ServerInitConfig>,
    ) -> Arc<Translator> {
        let ids: Vec<ServerId> = configs
            .iter()
            .map(|init| init.server_config().id())
            .collect();
        let roots: Vec<PathBuf> = (0..configs.len())
            .map(|number| PathBuf::from(format!("/instance/{number}")))
            .collect();
        let matched: Vec<_> = (0..configs.len()).map(crate::config::RootIndex).collect();
        let assignment = RootAssignment::new(&roots, &matched).unwrap();
        let scopes: Vec<InstanceScope> = InstanceScope::all(assignment).collect();
        let router = ToolRouter::from_instances(
            configs
                .iter()
                .map(ServerInitConfig::server_config)
                .zip(scopes.iter().map(Some)),
            &roots,
        )
        .unwrap();
        let translator = builder
            .with_router(router)
            .with_entry_servers(
                ids.iter().cloned().collect(),
                HashMap::from([(ServerId::from_static("rust"), ids.clone())]),
            )
            .with_notification_wiring(Arc::new(NoopWiring::default()))
            .build();
        for init in configs {
            translator.register_dormant(init).await;
        }
        translator
    }

    fn named(mut init: ServerInitConfig, number: usize) -> ServerInitConfig {
        init.server_config_mut().name = Some(ServerId::new(format!("rust#{number}")).unwrap());
        init
    }

    #[cfg(unix)]
    mod symbol_search {
        use std::path::Path;

        use super::*;
        use crate::bridge::WorkspaceQuery;
        use crate::bridge::translator::ServerStatus;
        use crate::config::{IndexingReadyTimeoutSecs, ServerStartConcurrency};

        /// An `sh` server answering `initialize` and `workspace/symbol`. With
        /// `crash_once`, its first run exits right after `initialize`.
        fn symbol_server(dir: &Path, number: usize, crash_once: bool) -> ServerInitConfig {
            let dir = dir.join(number.to_string());
            std::fs::create_dir(&dir).unwrap();
            let crashed = dir.join("crashed");
            if !crash_once {
                std::fs::write(&crashed, "").unwrap();
            }
            let script = format!(
                r#"while :; do
len=0
while IFS= read -r header; do
  header=$(printf '%s' "$header" | tr -d '\r')
  [ -z "$header" ] && break
  case "$header" in Content-Length:*) len=${{header#Content-Length: }} ;; esac
done
[ "$len" -gt 0 ] || exit 0
request=$(dd bs=1 count="$len" 2>/dev/null)
id=$(printf '%s' "$request" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
case "$request" in *'"method":"exit"'*) exit 0 ;; esac
[ -n "$id" ] || continue
case "$request" in
  *'"initialize"'*) result='{{"capabilities":{{"workspaceSymbolProvider":true}}}}' ;;
  *'"workspace/symbol"'*) result='[]' ;;
  *) result=null ;;
esac
body="{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":$result}}"
printf 'Content-Length: %d\r\n\r\n%s' ${{#body}} "$body"
case "$request" in
  *'"initialize"'*) [ -f '{crashed}' ] || {{ touch '{crashed}'; exit 1; }} ;;
esac
done
"#,
                crashed = crashed.display()
            );
            named(
                crate::test_lsp::sh_script_init_config(&dir, &script),
                number,
            )
        }

        async fn search(translator: &Translator) -> Vec<(String, ServerStatus)> {
            let query = WorkspaceQuery::new("x").unwrap();
            translator
                .handle_workspace_symbol(query, None, 10)
                .await
                .unwrap()
                .servers
                .into_iter()
                .map(|outcome| (outcome.server.to_string(), outcome.status))
                .collect()
        }

        fn answered(status: &ServerStatus) -> bool {
            matches!(status, ServerStatus::Answered { .. })
        }

        /// #1144: a search covers every root, so the instances of a split entry
        /// are started for it.
        #[tokio::test]
        async fn a_symbol_search_starts_every_dormant_instance() {
            let dir = tempfile::tempdir().unwrap();
            let translator = instances(vec![
                symbol_server(dir.path(), 1, false),
                symbol_server(dir.path(), 2, false),
            ])
            .await;

            let outcomes = search(&translator).await;

            assert_eq!(outcomes.len(), 2);
            assert!(
                outcomes.iter().all(|(_, status)| answered(status)),
                "{outcomes:?}"
            );
            assert_eq!(translator.registered_server_count(), 2);
            translator.shutdown_servers().await;
        }

        /// #1172: starting an on-demand server for the first time must not set
        /// `index_coverage.server_restarted`.
        #[tokio::test]
        async fn first_on_demand_start_does_not_report_server_restarted() {
            let dir = tempfile::tempdir().unwrap();
            let translator = instances(vec![symbol_server(dir.path(), 1, false)]).await;

            let query = WorkspaceQuery::new("x").unwrap();
            let result = translator
                .handle_workspace_symbol(query, None, 10)
                .await
                .unwrap();

            assert!(result.symbols.is_empty());
            let coverage = result
                .index_coverage
                .as_ref()
                .expect("empty workspace symbol search reports index_coverage");
            assert!(
                !coverage.server_restarted,
                "first on-demand start must not report server_restarted: {coverage:?}"
            );
            translator.shutdown_servers().await;
        }

        #[tokio::test]
        async fn a_symbol_search_respawns_a_crashed_instance() {
            let dir = tempfile::tempdir().unwrap();
            let translator = instances(vec![
                symbol_server(dir.path(), 1, true),
                symbol_server(dir.path(), 2, false),
            ])
            .await;
            let crashed = ServerId::from_static("rust#1");
            translator
                .start_on_demand(&crashed, far(), BackoffPolicy::Honor)
                .await
                .unwrap();
            while translator.dead_server_config(&crashed).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // A crash within the first second counts towards the respawn backoff.
            tokio::time::sleep(Duration::from_millis(1100)).await;

            let outcomes = search(&translator).await;

            assert!(
                outcomes.iter().all(|(_, status)| answered(status)),
                "{outcomes:?}"
            );
            translator.shutdown_servers().await;
        }

        /// A server that never answers `initialize`.
        fn silent_server(dir: &Path, number: usize) -> ServerInitConfig {
            let dir = dir.join(number.to_string());
            std::fs::create_dir(&dir).unwrap();
            let init = crate::test_lsp::sh_script_init_config(&dir, "exec sleep 60\n");
            named(init, number)
        }

        /// Searches start one server at a time and wait the shortest time for it.
        fn one_start_at_a_time() -> TranslatorBuilder {
            Translator::builder()
                .with_max_concurrent_server_starts(ServerStartConcurrency::new(1).unwrap())
                .with_indexing_ready_timeout(IndexingReadyTimeoutSecs::new(4).unwrap())
        }

        /// The first instance holds the only start slot past the deadline, so
        /// the second stays queued, while the running third needs none.
        #[tokio::test]
        async fn a_symbol_search_starts_instances_within_the_start_limit() {
            let dir = tempfile::tempdir().unwrap();
            let servers = vec![
                silent_server(dir.path(), 1),
                silent_server(dir.path(), 2),
                symbol_server(dir.path(), 3, false),
            ];
            let translator = instances_on(one_start_at_a_time(), servers).await;
            translator
                .start_on_demand(
                    &ServerId::from_static("rust#3"),
                    far(),
                    BackoffPolicy::Honor,
                )
                .await
                .unwrap();

            let outcomes = search(&translator).await;

            assert_eq!(
                outcomes[..2],
                [
                    ("rust#1".to_owned(), ServerStatus::Initializing),
                    ("rust#2".to_owned(), ServerStatus::NotStarted),
                ]
            );
            assert!(answered(&outcomes[2].1), "{outcomes:?}");
            // The hung start would hold shutdown for its whole grace period.
            translator.abort_transitions.cancel();
            translator.shutdown_servers().await;
        }

        #[tokio::test]
        async fn a_symbol_search_reports_an_instance_that_fails_to_start() {
            let dir = tempfile::tempdir().unwrap();
            let broken = named(
                ServerInitConfig::new(
                    unstartable(),
                    crate::bridge::WorkspaceRoots::default(),
                    PositionEncodings::DEFAULT,
                    Arc::default(),
                ),
                2,
            );
            let translator = instances(vec![symbol_server(dir.path(), 1, false), broken]).await;

            let outcomes = search(&translator).await;

            assert!(answered(&outcomes[0].1), "{outcomes:?}");
            assert_eq!(
                outcomes[1],
                ("rust#2".to_owned(), ServerStatus::Unavailable)
            );
            translator.shutdown_servers().await;
        }
    }

    /// `restart_server` takes the entry id for all of its instances.
    #[tokio::test]
    async fn restarting_the_entry_id_restarts_every_instance() {
        let configs = [1, 2].map(|number| {
            named(
                ServerInitConfig::new(
                    unstartable(),
                    crate::bridge::WorkspaceRoots::default(),
                    PositionEncodings::DEFAULT,
                    Arc::default(),
                ),
                number,
            )
        });
        let translator = instances(configs.into()).await;

        let result = translator
            .restart_servers(restart_of(&ServerId::from_static("rust")))
            .await
            .unwrap();

        let restarted: Vec<&str> = result
            .servers
            .iter()
            .map(|entry| entry.server_id.as_str())
            .collect();
        assert_eq!(restarted, ["rust#1", "rust#2"]);
    }
}
