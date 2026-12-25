//! Per-server state of the [`Translator`](super::Translator), one value per server.
//!
//! A server's status, respawn bookkeeping and restart bookkeeping live in one
//! [`ServerSlot`], read and replaced under one lock, so no reader can see a
//! client next to the wrong server, or a server that is neither registered
//! nor expected. The translator-wide lifecycle is one [`Phase`].

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::{Mutex, watch};
use tokio::task::AbortHandle;
use tokio::time::Instant;

use super::pull_support::{PullProbe, PullSupport};
use super::respawn::RespawnBackoff;
use super::restart::RestartGeneration;
use super::save_support::SaveSupport;
use crate::config::ServerId;
use crate::error::ServerSpawnFailure;
use crate::lsp::{ConnectionId, LspClient, LspServer, ServerInitConfig};

/// What a running slot holds.
///
/// Production builds only have [`Self::Process`], whose client is the
/// server's own, so the two can never disagree. The test-only variants keep
/// fixtures that register a bare client, or a client next to a stub server,
/// working.
#[derive(Debug)]
#[cfg_attr(
    test,
    expect(
        clippy::large_enum_variant,
        reason = "the test-only ClientOnly variant holds just a client"
    )
)]
pub(super) enum Backend {
    /// A spawned server and, through it, its client.
    Process(LspServer),
    /// A client with no server: capabilities unknown, never respawned.
    #[cfg(test)]
    ClientOnly(LspClient),
    /// A routing client next to a server that supplies capabilities and
    /// lifecycle.
    #[cfg(test)]
    Split {
        client: LspClient,
        server: LspServer,
    },
}

impl Backend {
    /// The client requests are routed to.
    pub(super) const fn client(&self) -> &LspClient {
        match self {
            Self::Process(server) => server.client(),
            #[cfg(test)]
            Self::ClientOnly(client) | Self::Split { client, .. } => client,
        }
    }

    /// The server, when there is one.
    #[cfg_attr(
        not(test),
        expect(
            clippy::unnecessary_wraps,
            reason = "the test-only ClientOnly variant has no server"
        )
    )]
    pub(super) const fn server(&self) -> Option<&LspServer> {
        match self {
            Self::Process(server) => Some(server),
            #[cfg(test)]
            Self::ClientOnly(_) => None,
            #[cfg(test)]
            Self::Split { server, .. } => Some(server),
        }
    }

    /// The server, mutably, when there is one.
    #[cfg_attr(
        not(test),
        expect(
            clippy::unnecessary_wraps,
            reason = "the test-only ClientOnly variant has no server"
        )
    )]
    pub(super) const fn server_mut(&mut self) -> Option<&mut LspServer> {
        match self {
            Self::Process(server) => Some(server),
            #[cfg(test)]
            Self::ClientOnly(_) => None,
            #[cfg(test)]
            Self::Split { server, .. } => Some(server),
        }
    }
}

/// Where one server stands.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "one value per configured server; boxing the backend buys nothing"
)]
pub(super) enum ServerStatus {
    /// Configured and applicable, not registered yet. Keeps the failure it
    /// had before, if any, so clearing the expectation does not lose it.
    Expected {
        prior_failure: Option<ServerSpawnFailure>,
    },
    /// Registered and serving.
    Running(Backend),
    /// Taken out for a manual restart; its backend is held by the restart.
    /// Reads as expected, but startup settlement and expectation clearing
    /// leave it alone, so a restart in flight is never mistaken for a
    /// pending startup.
    Restarting,
    /// Failed to start; terminal until mcpls restarts.
    Failed(ServerSpawnFailure),
    /// Shut down; its client is kept so late callers fail with
    /// `ServerTerminated` from the dead connection.
    Stopped(LspClient),
    /// Starts on demand and is not running; keeps what a start needs.
    Dormant {
        init: Box<ServerInitConfig>,
        cause: DormantCause,
    },
    /// Being started on demand or stopped for idleness.
    Transition {
        kind: TransitionKind,
        init: Box<ServerInitConfig>,
        done: watch::Receiver<TransitionState>,
    },
}

/// Why a dormant server is not running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DormantCause {
    /// It was never started, or its last start failed.
    NotStarted,
    /// It was stopped after being idle.
    IdleStopped,
}

/// What a server in transition is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TransitionKind {
    Starting,
    Stopping,
}

/// Where a transition stands, as its waiters see it.
#[derive(Debug, Clone)]
pub(super) enum TransitionState {
    InProgress,
    /// The server runs.
    Started,
    /// The server was stopped; a waiter may start it again.
    Stopped,
    /// The start failed.
    Failed(Box<ServerSpawnFailure>),
}

/// How a server that is not running can be brought up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IdleState {
    Dormant,
    Starting,
    Stopping,
}

/// Marks one routed request on a server, so it is not stopped for idleness
/// while the request runs.
#[derive(Debug)]
pub(super) struct RouteLease(Arc<AtomicUsize>);

impl RouteLease {
    fn take(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(count))
    }
}

impl Drop for RouteLease {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Manual-restart bookkeeping of one server.
#[derive(Debug, Default)]
pub(super) struct RestartState {
    /// Count of completed manual restarts.
    pub(super) generation: RestartGeneration,
    /// When the last manual restart attempt started or completed.
    pub(super) last_attempt: Option<Instant>,
}

/// Everything the translator tracks for one server.
#[derive(Debug)]
pub(super) struct ServerSlot {
    status: ServerStatus,
    /// Single-flight lock for respawn and restart of this server.
    pub(super) respawn_lock: Arc<Mutex<()>>,
    /// Crash-loop backoff of automatic respawns.
    pub(super) backoff: Option<RespawnBackoff>,
    pub(super) restart: RestartState,
    /// The task consuming this server's notification lanes.
    pub(super) notification_task: Option<AbortHandle>,
    /// Routed requests in progress, see [`RouteLease`].
    leases: Arc<AtomicUsize>,
    /// What a pull request showed about the process behind the connection;
    /// read back only while that connection is the running one.
    pull_probe: Option<(ConnectionId, PullProbe)>,
}

impl ServerStatus {
    /// Whether the server is yet to register: pending startup or restarting.
    const fn awaits_registration(&self) -> bool {
        matches!(self, Self::Expected { .. } | Self::Restarting)
    }
}

impl ServerSlot {
    /// Takes the server of an idle slot out to stop it, when nothing uses it:
    /// running, no lease, `is_idle` for its client, and no respawn or restart
    /// in flight.
    fn begin_stop(&mut self, is_idle: impl FnOnce(&LspServer) -> bool) -> Option<Stopping> {
        if self.leases.load(Ordering::Acquire) != 0 {
            return None;
        }
        let ServerStatus::Running(backend) = &self.status else {
            return None;
        };
        if !backend.server().is_some_and(is_idle) {
            return None;
        }
        // Held until the status reads `Transition`.
        let respawn_idle = Arc::clone(&self.respawn_lock).try_lock_owned().ok()?;
        let init = Box::new(backend.server()?.init_config().clone());
        let (sender, done) = watch::channel(TransitionState::InProgress);
        let previous = std::mem::replace(
            &mut self.status,
            ServerStatus::Transition {
                kind: TransitionKind::Stopping,
                init: init.clone(),
                done,
            },
        );
        drop(respawn_idle);
        let ServerStatus::Running(Backend::Process(server)) = previous else {
            self.status = previous;
            return None;
        };
        Some(Stopping {
            server,
            init,
            sender,
        })
    }

    fn new(status: ServerStatus) -> Self {
        Self {
            status,
            respawn_lock: Arc::new(Mutex::new(())),
            backoff: None,
            restart: RestartState::default(),
            notification_task: None,
            leases: Arc::default(),
            pull_probe: None,
        }
    }
}

/// The translator's server slots, keyed by routing identity.
#[derive(Debug, Default)]
pub(super) struct Servers(HashMap<ServerId, ServerSlot>);

impl Servers {
    pub(super) fn get(&self, id: &ServerId) -> Option<&ServerSlot> {
        self.0.get(id)
    }

    pub(super) fn get_mut(&mut self, id: &ServerId) -> Option<&mut ServerSlot> {
        self.0.get_mut(id)
    }

    /// What a pull request showed about `id`'s running process; a result
    /// recorded for a replaced process reads as untried.
    pub(super) fn pull_probe(&self, id: &ServerId) -> PullProbe {
        let Some(slot) = self.0.get(id) else {
            return PullProbe::default();
        };
        match (slot.pull_probe, self.client_ref(id)) {
            (Some((conn, probe)), Some(client)) if conn == client.connection_id() => probe,
            _ => PullProbe::default(),
        }
    }

    /// Moves the probe of `id`'s process from what it is now, atomically under
    /// the caller's guard. Returns the new probe, or `None` when `conn` is no
    /// longer the running connection and nothing was recorded.
    pub(super) fn update_pull_probe(
        &mut self,
        id: &ServerId,
        conn: ConnectionId,
        next: impl FnOnce(PullProbe) -> PullProbe,
    ) -> Option<PullProbe> {
        if self.client_ref(id)?.connection_id() != conn {
            return None;
        }
        let current = self.pull_probe(id);
        let probe = next(current);
        self.0.get_mut(id)?.pull_probe = Some((conn, probe));
        Some(probe)
    }

    /// Every slot id, in no order.
    pub(super) fn ids(&self) -> impl Iterator<Item = &ServerId> {
        self.0.keys()
    }

    /// The client of a running or stopped server.
    pub(super) fn client(&self, id: &ServerId) -> Option<LspClient> {
        self.client_ref(id).cloned()
    }

    /// The client of a running or stopped server, borrowed, for readers that
    /// only look at it under the guard.
    pub(super) fn client_ref(&self, id: &ServerId) -> Option<&LspClient> {
        match &self.0.get(id)?.status {
            ServerStatus::Running(backend) => Some(backend.client()),
            ServerStatus::Stopped(client) => Some(client),
            ServerStatus::Expected { .. }
            | ServerStatus::Restarting
            | ServerStatus::Failed(_)
            | ServerStatus::Dormant { .. }
            | ServerStatus::Transition { .. } => None,
        }
    }

    /// The clients of every running or stopped server.
    pub(super) fn clients(&self) -> impl Iterator<Item = &LspClient> {
        self.0.values().filter_map(|slot| match &slot.status {
            ServerStatus::Running(backend) => Some(backend.client()),
            ServerStatus::Stopped(client) => Some(client),
            ServerStatus::Expected { .. }
            | ServerStatus::Restarting
            | ServerStatus::Failed(_)
            | ServerStatus::Dormant { .. }
            | ServerStatus::Transition { .. } => None,
        })
    }

    /// What is known about `id` answering `textDocument/diagnostic`: whether
    /// its running process advertises a pull provider, with what its probe
    /// showed.
    pub(super) fn pull_support(&self, id: &ServerId) -> PullSupport {
        let advertised = self
            .server(id)
            .is_some_and(|server| server.capabilities().diagnostic_provider.is_some());
        PullSupport::of(advertised, self.pull_probe(id))
    }

    /// Whether the running process of `id` asked for `textDocument/didSave`.
    pub(super) fn save_support(&self, id: &ServerId) -> SaveSupport {
        SaveSupport::of(
            self.server(id)
                .and_then(|server| server.capabilities().text_document_sync.as_ref()),
        )
    }

    /// The server of a running slot that has one.
    pub(super) fn server(&self, id: &ServerId) -> Option<&LspServer> {
        match &self.0.get(id)?.status {
            ServerStatus::Running(backend) => backend.server(),
            _ => None,
        }
    }

    /// The server of a running slot that has one, mutably.
    pub(super) fn server_mut(&mut self, id: &ServerId) -> Option<&mut LspServer> {
        match &mut self.0.get_mut(id)?.status {
            ServerStatus::Running(backend) => backend.server_mut(),
            _ => None,
        }
    }

    /// Every running server with its id.
    pub(super) fn running_servers(&self) -> impl Iterator<Item = (&ServerId, &LspServer)> {
        self.0.iter().filter_map(|(id, slot)| match &slot.status {
            ServerStatus::Running(backend) => backend.server().map(|server| (id, server)),
            _ => None,
        })
    }

    pub(super) fn is_expected(&self, id: &ServerId) -> bool {
        self.0
            .get(id)
            .is_some_and(|slot| slot.status.awaits_registration())
    }

    /// Whether any server is still expected to register.
    pub(super) fn any_expected(&self) -> bool {
        self.0
            .values()
            .any(|slot| slot.status.awaits_registration())
    }

    /// The ids of every expected server.
    pub(super) fn expected(&self) -> HashSet<ServerId> {
        self.0
            .iter()
            .filter(|(_, slot)| slot.status.awaits_registration())
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// The recorded startup failure of `id`.
    pub(super) fn failure(&self, id: &ServerId) -> Option<&ServerSpawnFailure> {
        match &self.0.get(id)?.status {
            ServerStatus::Failed(failure)
            | ServerStatus::Expected {
                prior_failure: Some(failure),
            } => Some(failure),
            _ => None,
        }
    }

    /// Every recorded startup failure, ordered by routing identity.
    pub(super) fn failures(&self) -> Vec<ServerSpawnFailure> {
        let mut failures: Vec<ServerSpawnFailure> = self
            .0
            .keys()
            .filter_map(|id| self.failure(id).cloned())
            .collect();
        failures.sort_by(|a, b| a.server_id.as_str().cmp(b.server_id.as_str()));
        failures
    }

    /// Marks exactly the servers of `set` as expected: absent and failed ones
    /// become expected (a failed one remembers its failure), a running one is
    /// unchanged, and an expected one outside `set` stops being expected.
    pub(super) fn set_expected(&mut self, set: &HashSet<ServerId>) {
        for id in set {
            match self.0.get_mut(id) {
                None => {
                    self.0.insert(
                        id.clone(),
                        ServerSlot::new(ServerStatus::Expected {
                            prior_failure: None,
                        }),
                    );
                }
                Some(slot) => {
                    if let ServerStatus::Failed(failure) = &slot.status {
                        slot.status = ServerStatus::Expected {
                            prior_failure: Some(failure.clone()),
                        };
                    }
                }
            }
        }
        self.clear_expected_except(set);
    }

    /// Stops expecting every server.
    pub(super) fn clear_expected(&mut self) {
        self.clear_expected_except(&HashSet::new());
    }

    fn clear_expected_except(&mut self, keep: &HashSet<ServerId>) {
        self.0.retain(|id, slot| {
            if keep.contains(id) {
                return true;
            }
            match &mut slot.status {
                ServerStatus::Expected {
                    prior_failure: Some(failure),
                } => {
                    slot.status = ServerStatus::Failed(failure.clone());
                    true
                }
                ServerStatus::Expected {
                    prior_failure: None,
                } => false,
                _ => true,
            }
        });
    }

    /// Notes `failure` for an expected server without ending its expectation,
    /// so lookups keep reporting it as initializing until the router has been
    /// re-derived; [`Self::record_failure`] then settles it.
    pub(super) fn announce_failure(&mut self, failure: &ServerSpawnFailure) {
        if let Some(slot) = self.0.get_mut(&failure.server_id)
            && matches!(slot.status, ServerStatus::Expected { .. })
        {
            slot.status = ServerStatus::Expected {
                prior_failure: Some(failure.clone()),
            };
        }
    }

    /// Records `failure` for its server unless that server is running. An
    /// expected server becomes failed. Returns whether the server was
    /// expected.
    pub(super) fn record_failure(&mut self, failure: &ServerSpawnFailure) -> bool {
        match self.0.get_mut(&failure.server_id) {
            None => {
                self.0.insert(
                    failure.server_id.clone(),
                    ServerSlot::new(ServerStatus::Failed(failure.clone())),
                );
                false
            }
            Some(slot) => match &slot.status {
                ServerStatus::Expected { .. } => {
                    slot.status = ServerStatus::Failed(failure.clone());
                    true
                }
                ServerStatus::Failed(_) => {
                    slot.status = ServerStatus::Failed(failure.clone());
                    false
                }
                ServerStatus::Running(_)
                | ServerStatus::Restarting
                | ServerStatus::Stopped(_)
                | ServerStatus::Dormant { .. }
                | ServerStatus::Transition { .. } => {
                    tracing::debug!(
                        id = %failure.server_id,
                        "startup failure ignored: the server is registered"
                    );
                    false
                }
            },
        }
    }

    /// Records that every config in `configs` that is not registered or
    /// already failed died with its init task.
    pub(super) fn fail_unsettled(&mut self, configs: impl IntoIterator<Item = ServerSpawnFailure>) {
        for failure in configs {
            let settled = matches!(
                self.0.get(&failure.server_id).map(|slot| &slot.status),
                Some(
                    ServerStatus::Running(_)
                        | ServerStatus::Restarting
                        | ServerStatus::Stopped(_)
                        | ServerStatus::Dormant { .. }
                        | ServerStatus::Transition { .. }
                        | ServerStatus::Failed(_)
                        | ServerStatus::Expected {
                            prior_failure: Some(_)
                        }
                )
            );
            if !settled {
                self.record_failure(&failure);
            }
        }
    }

    /// Registers `backend` under `id`, replacing whatever the slot held.
    ///
    /// Returns whether the server was expected, and the running backend it
    /// displaced, so the caller drops it after releasing the guard.
    pub(super) fn register(&mut self, id: ServerId, backend: Backend) -> Registered {
        if let Some(slot) = self.0.get_mut(&id) {
            let was_expected = matches!(slot.status, ServerStatus::Expected { .. });
            let displaced =
                match std::mem::replace(&mut slot.status, ServerStatus::Running(backend)) {
                    ServerStatus::Running(previous) => Some(previous),
                    _ => None,
                };
            return Registered {
                was_expected,
                displaced,
            };
        }
        self.0
            .insert(id, ServerSlot::new(ServerStatus::Running(backend)));
        Registered {
            was_expected: false,
            displaced: None,
        }
    }

    /// Takes the backend of a running `id` out for a restart, leaving the slot
    /// `Restarting` so no caller finds the server in neither state.
    pub(super) fn take_for_restart(&mut self, id: &ServerId) -> Option<Backend> {
        let slot = self.0.get_mut(id)?;
        if !matches!(slot.status, ServerStatus::Running(_)) {
            return None;
        }
        match std::mem::replace(&mut slot.status, ServerStatus::Restarting) {
            ServerStatus::Running(backend) => Some(backend),
            other => {
                slot.status = other;
                None
            }
        }
    }

    /// Puts a backend taken by [`Self::take_for_restart`] back, unless the
    /// slot was settled by someone else meanwhile.
    ///
    /// Returns the backend when the slot was settled by someone else, so the
    /// caller drops it after releasing the guard.
    pub(super) fn restore(&mut self, id: &ServerId, backend: Backend) -> Option<Backend> {
        match self.0.get_mut(id) {
            Some(slot) if matches!(slot.status, ServerStatus::Restarting) => {
                slot.status = ServerStatus::Running(backend);
                None
            }
            None => {
                self.0
                    .insert(id.clone(), ServerSlot::new(ServerStatus::Running(backend)));
                None
            }
            Some(_) => Some(backend),
        }
    }

    /// Removes the backend of `id` for good, leaving the slot stopped, and
    /// returns its server.
    pub(super) fn remove_server(&mut self, id: &ServerId) -> Option<LspServer> {
        let slot = self.0.get_mut(id)?;
        if !matches!(slot.status, ServerStatus::Running(_)) {
            return None;
        }
        match std::mem::replace(
            &mut slot.status,
            ServerStatus::Expected {
                prior_failure: None,
            },
        ) {
            ServerStatus::Running(Backend::Process(server)) => {
                slot.status = ServerStatus::Stopped(server.client().clone());
                Some(server)
            }
            #[cfg(test)]
            ServerStatus::Running(Backend::Split { client, server }) => {
                slot.status = ServerStatus::Stopped(client);
                Some(server)
            }
            #[cfg(test)]
            ServerStatus::Running(backend @ Backend::ClientOnly(_)) => {
                slot.status = ServerStatus::Running(backend);
                None
            }
            other => {
                slot.status = other;
                None
            }
        }
    }

    /// Stops every running server that has one, for shutdown, returning them.
    pub(super) fn drain_servers(&mut self) -> Vec<(ServerId, LspServer)> {
        let ids: Vec<ServerId> = self.0.keys().cloned().collect();
        let mut drained = Vec::new();
        for id in ids {
            if let Some(server) = self.remove_server(&id) {
                drained.push((id, server));
            }
        }
        drained
    }

    /// The settlement of every slot, for re-deriving the routing table.
    pub(super) fn settlements(&self) -> HashMap<ServerId, crate::config::ServerSettlement> {
        use crate::config::ServerSettlement;

        self.0
            .iter()
            .map(|(id, slot)| {
                let settlement = match &slot.status {
                    ServerStatus::Running(_)
                    | ServerStatus::Stopped(_)
                    | ServerStatus::Dormant { .. }
                    | ServerStatus::Transition { .. } => ServerSettlement::Registered,
                    ServerStatus::Failed(_)
                    | ServerStatus::Expected {
                        prior_failure: Some(_),
                    } => ServerSettlement::Failed,
                    ServerStatus::Expected {
                        prior_failure: None,
                    }
                    | ServerStatus::Restarting => ServerSettlement::Pending,
                };
                (id.clone(), settlement)
            })
            .collect()
    }

    /// The config of a dormant or transitioning server.
    pub(super) fn dormant_config(&self, id: &ServerId) -> Option<ServerInitConfig> {
        match &self.0.get(id)?.status {
            ServerStatus::Dormant { init, .. } | ServerStatus::Transition { init, .. } => {
                Some((**init).clone())
            }
            _ => None,
        }
    }

    /// Marks `init`'s server as one that starts on demand, unless it runs.
    pub(super) fn register_dormant(&mut self, id: ServerId, init: ServerInitConfig) {
        let status = ServerStatus::Dormant {
            init: Box::new(init),
            cause: DormantCause::NotStarted,
        };
        match self.0.get_mut(&id) {
            Some(slot) if matches!(slot.status, ServerStatus::Running(_)) => {}
            Some(slot) => slot.status = status,
            None => {
                self.0.insert(id, ServerSlot::new(status));
            }
        }
    }

    /// Where a server that is not running stands; `None` otherwise.
    pub(super) fn idle_state(&self, id: &ServerId) -> Option<IdleState> {
        match &self.0.get(id)?.status {
            ServerStatus::Dormant { .. } => Some(IdleState::Dormant),
            ServerStatus::Transition {
                kind: TransitionKind::Starting,
                ..
            } => Some(IdleState::Starting),
            ServerStatus::Transition {
                kind: TransitionKind::Stopping,
                ..
            } => Some(IdleState::Stopping),
            _ => None,
        }
    }

    /// The client of `id` with a lease on its slot, taken under this guard.
    pub(super) fn lease(&self, id: &ServerId) -> Option<(LspClient, RouteLease)> {
        let client = self.client(id)?;
        Some((client, RouteLease::take(&self.0.get(id)?.leases)))
    }

    /// Starts a transition of a dormant `id` towards running, or says what
    /// there is to wait for.
    pub(super) fn begin_start(&mut self, id: &ServerId) -> BeginStart {
        let Some(slot) = self.0.get_mut(id) else {
            return BeginStart::Unavailable;
        };
        match &slot.status {
            ServerStatus::Running(_) | ServerStatus::Stopped(_) => BeginStart::Running,
            ServerStatus::Transition { done, .. } => BeginStart::Wait(done.clone()),
            ServerStatus::Failed(failure) => BeginStart::Failed(Box::new(failure.clone())),
            ServerStatus::Expected { .. } | ServerStatus::Restarting => BeginStart::Unavailable,
            ServerStatus::Dormant { init, cause } => {
                tracing::debug!(%id, ?cause, "starting a server on demand");
                let init = init.clone();
                let (sender, done) = watch::channel(TransitionState::InProgress);
                slot.status = ServerStatus::Transition {
                    kind: TransitionKind::Starting,
                    init: init.clone(),
                    done: done.clone(),
                };
                BeginStart::Spawn { init, sender, done }
            }
        }
    }

    /// [`ServerSlot::begin_stop`] for every server.
    pub(super) fn begin_stops(
        &mut self,
        is_idle: impl Fn(&LspServer) -> bool,
    ) -> Vec<(ServerId, Stopping)> {
        self.0
            .iter_mut()
            .filter_map(|(id, slot)| Some((id.clone(), slot.begin_stop(&is_idle)?)))
            .collect()
    }

    /// Makes a slot still in transition dormant again; does nothing for any
    /// other. Returns whether it did.
    pub(super) fn restore_dormant(&mut self, id: &ServerId, cause: DormantCause) -> bool {
        let Some(slot) = self.0.get_mut(id) else {
            return false;
        };
        let ServerStatus::Transition { init, .. } = &slot.status else {
            return false;
        };
        slot.status = ServerStatus::Dormant {
            init: init.clone(),
            cause,
        };
        true
    }

    /// The respawn lock of `id`, or a detached one for an unknown id (nobody
    /// else can be racing on a server that has no slot).
    pub(super) fn respawn_lock(&self, id: &ServerId) -> Arc<Mutex<()>> {
        self.0.get(id).map_or_else(
            || Arc::new(Mutex::new(())),
            |slot| Arc::clone(&slot.respawn_lock),
        )
    }

    /// The slot of `id`, created running with `backend` when absent.
    ///
    /// A stopped slot is never revived: the new backend is handed back as the
    /// `Err`, for the caller to drop outside the guard.
    pub(super) fn slot_for_swap(
        &mut self,
        id: &ServerId,
        backend: Backend,
    ) -> Result<Option<Backend>, Box<Backend>> {
        if let Some(slot) = self.0.get_mut(id) {
            if matches!(slot.status, ServerStatus::Stopped(_)) {
                return Err(Box::new(backend));
            }
            return Ok(
                match std::mem::replace(&mut slot.status, ServerStatus::Running(backend)) {
                    ServerStatus::Running(old) => Some(old),
                    _ => None,
                },
            );
        }
        self.0
            .insert(id.clone(), ServerSlot::new(ServerStatus::Running(backend)));
        Ok(None)
    }

    /// Test-only: registers a bare client, next to the server already there.
    #[cfg(test)]
    pub(super) fn register_test_client(&mut self, id: ServerId, client: LspClient) {
        let backend = match self.0.get_mut(&id).map(|slot| {
            std::mem::replace(
                &mut slot.status,
                ServerStatus::Expected {
                    prior_failure: None,
                },
            )
        }) {
            Some(ServerStatus::Running(
                Backend::Process(server) | Backend::Split { server, .. },
            )) => Backend::Split { client, server },
            _ => Backend::ClientOnly(client),
        };
        self.register(id, backend);
    }

    /// Test-only: registers a bare server, next to the client already there.
    #[cfg(test)]
    pub(super) fn register_test_server(&mut self, id: ServerId, server: LspServer) {
        let backend = match self.0.get_mut(&id).map(|slot| {
            std::mem::replace(
                &mut slot.status,
                ServerStatus::Expected {
                    prior_failure: None,
                },
            )
        }) {
            Some(ServerStatus::Running(
                Backend::ClientOnly(client) | Backend::Split { client, .. },
            )) => Backend::Split { client, server },
            _ => Backend::Process(server),
        };
        self.register(id, backend);
    }
}

/// What [`Servers::begin_start`] found.
pub(super) enum BeginStart {
    /// The server runs.
    Running,
    /// A transition is under way.
    Wait(watch::Receiver<TransitionState>),
    /// The caller has to start it and report into `sender`.
    Spawn {
        init: Box<ServerInitConfig>,
        sender: watch::Sender<TransitionState>,
        done: watch::Receiver<TransitionState>,
    },
    /// The server failed at startup.
    Failed(Box<ServerSpawnFailure>),
    /// Not a server that can be started now.
    Unavailable,
}

/// A server taken out by [`Servers::begin_stops`].
pub(super) struct Stopping {
    pub(super) server: LspServer,
    pub(super) init: Box<ServerInitConfig>,
    pub(super) sender: watch::Sender<TransitionState>,
}

/// What [`Servers::register`] found in the slot it overwrote.
#[derive(Debug)]
pub(super) struct Registered {
    /// The server was waiting for its startup to settle.
    pub(super) was_expected: bool,
    /// A running backend that the registration replaced.
    pub(super) displaced: Option<Backend>,
}

/// The translator-wide lifecycle, one value instead of three flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Phase {
    /// Nothing started yet.
    #[default]
    Idle,
    /// The initial servers are still settling.
    Settling,
    /// Startup settled.
    Settled,
    /// The background init task panicked, so no notification wiring will come.
    InitPanicked,
    /// Shutdown has begun; terminal.
    ShuttingDown,
}

impl Phase {
    pub(super) const fn begin_startup(&mut self) {
        if matches!(self, Self::Idle | Self::Settled) {
            *self = Self::Settling;
        }
    }

    pub(super) fn finish_startup(&mut self) {
        if *self == Self::Settling {
            *self = Self::Settled;
        }
    }

    pub(super) fn init_panicked(&mut self) {
        if *self != Self::ShuttingDown {
            *self = Self::InitPanicked;
        }
    }

    pub(super) const fn begin_shutdown(&mut self) {
        *self = Self::ShuttingDown;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::StartupFailure;

    #[test]
    fn test_phase_shutdown_is_terminal_and_init_panic_survives_settling() {
        let mut phase = Phase::default();
        phase.begin_startup();
        phase.init_panicked();
        phase.finish_startup();
        assert_eq!(phase, Phase::InitPanicked);

        phase.begin_shutdown();
        phase.init_panicked();
        phase.begin_startup();
        assert_eq!(phase, Phase::ShuttingDown);
    }

    #[test]
    fn test_phase_startup_guard_drop_only_leaves_settling() {
        let mut phase = Phase::Idle;
        phase.finish_startup();
        assert_eq!(phase, Phase::Idle);
        phase.begin_startup();
        phase.finish_startup();
        assert_eq!(phase, Phase::Settled);
    }

    fn failure(id: &str) -> ServerSpawnFailure {
        ServerSpawnFailure {
            server_id: ServerId::new(id).unwrap(),
            language_id: crate::config::LanguageId::from_static("rust"),
            command: crate::config::ServerCommand::from_static("x"),
            reason: StartupFailure::InitTaskPanicked,
        }
    }

    #[test]
    fn test_failed_then_expected_then_cleared_keeps_the_failure() {
        let mut servers = Servers::default();
        let id = ServerId::from_static("rust");
        servers.record_failure(&failure("rust"));
        servers.set_expected(&HashSet::from([id.clone()]));
        assert!(servers.is_expected(&id));
        assert!(servers.failure(&id).is_some());

        servers.clear_expected();

        assert!(!servers.is_expected(&id));
        assert!(servers.failure(&id).is_some());
    }

    #[test]
    fn test_failure_of_an_expected_server_settles_it_as_failed() {
        let mut servers = Servers::default();
        let id = ServerId::from_static("rust");
        servers.set_expected(&HashSet::from([id.clone()]));
        assert!(servers.record_failure(&failure("rust")));
        assert!(servers.failure(&id).is_some());
        assert!(!servers.is_expected(&id));
        assert_eq!(servers.failures().len(), 1);
    }

    fn running_backend() -> Backend {
        Backend::Process(LspServer::new_for_test(
            lsp_types::ServerCapabilities::default(),
        ))
    }

    #[tokio::test]
    async fn test_failure_on_a_running_or_stopped_slot_is_ignored() {
        let mut servers = Servers::default();
        let id = ServerId::from_static("rust");
        servers.register(id.clone(), running_backend());

        assert!(!servers.record_failure(&failure("rust")));
        assert!(servers.failure(&id).is_none());
        assert!(servers.server(&id).is_some());

        let stopped = servers.remove_server(&id);
        assert!(stopped.is_some());
        assert!(!servers.record_failure(&failure("rust")));
        assert!(servers.failure(&id).is_none());
    }

    #[tokio::test]
    async fn test_stopped_slot_keeps_the_dead_client_and_is_never_revived_by_a_swap() {
        let mut servers = Servers::default();
        let id = ServerId::from_static("rust");
        servers.register(id.clone(), running_backend());
        drop(servers.remove_server(&id));

        assert!(servers.client(&id).is_some());
        assert!(servers.server(&id).is_none());
        assert!(servers.slot_for_swap(&id, running_backend()).is_err());
        assert!(servers.server(&id).is_none());
    }

    #[tokio::test]
    async fn test_swap_replaces_the_backend_in_one_assignment_and_returns_the_old_one() {
        let mut servers = Servers::default();
        let id = ServerId::from_static("rust");
        servers.register(id.clone(), running_backend());

        let old = servers.slot_for_swap(&id, running_backend()).unwrap();

        assert!(old.is_some());
        let server = servers.server(&id).unwrap();
        assert!(std::ptr::eq(
            std::ptr::from_ref(server.client()),
            std::ptr::from_ref(server.client())
        ));
        assert!(servers.client(&id).is_some());
    }

    /// #666, #680: what a pull showed belongs to one connection; a swap or a
    /// registration starts the probe over, a restore keeps it, and a result
    /// from a replaced connection is ignored.
    #[tokio::test]
    async fn test_pull_probe_is_bound_to_the_running_connection() {
        let mut servers = Servers::default();
        let id = ServerId::from_static("rust");
        servers.register(id.clone(), running_backend());
        assert_eq!(servers.pull_probe(&id), PullProbe::Untried);
        let first = servers.client(&id).unwrap().connection_id();

        servers.update_pull_probe(&id, first, |_| PullProbe::Refused);
        let held = servers.take_for_restart(&id).unwrap();
        assert!(servers.restore(&id, held).is_none());
        assert_eq!(servers.pull_probe(&id), PullProbe::Refused);

        drop(servers.slot_for_swap(&id, running_backend()).unwrap());
        assert_eq!(servers.pull_probe(&id), PullProbe::Untried);
        let second = servers.client(&id).unwrap().connection_id();
        assert_ne!(first, second);

        assert_eq!(
            servers.update_pull_probe(&id, first, |_| PullProbe::Refused),
            None
        );
        assert_eq!(servers.pull_probe(&id), PullProbe::Untried);

        servers.update_pull_probe(&id, second, |_| PullProbe::Answered);
        drop(servers.register(id.clone(), running_backend()));
        assert_eq!(servers.pull_probe(&id), PullProbe::Untried);
    }

    #[tokio::test]
    async fn test_take_and_restore_round_trip_and_refuse_a_settled_slot() {
        let mut servers = Servers::default();
        let id = ServerId::from_static("rust");
        servers.register(id.clone(), running_backend());

        let held = servers.take_for_restart(&id).unwrap();
        assert!(servers.is_expected(&id));
        assert!(servers.restore(&id, held).is_none());
        assert!(servers.server(&id).is_some());

        let held = servers.take_for_restart(&id).unwrap();
        servers.register(id.clone(), running_backend());
        assert!(servers.restore(&id, held).is_some());
    }

    #[test]
    fn test_clear_expected_keeps_failed_and_drops_plain_expected() {
        let mut servers = Servers::default();
        let (failed, plain) = (
            ServerId::from_static("failed"),
            ServerId::from_static("plain"),
        );
        servers.record_failure(&failure("failed"));
        servers.set_expected(&HashSet::from([failed.clone(), plain.clone()]));

        servers.clear_expected();

        assert!(servers.failure(&failed).is_some());
        assert!(servers.get(&plain).is_none());
    }

    #[test]
    fn test_set_expected_drops_expectation_of_servers_outside_the_set() {
        let mut servers = Servers::default();
        let (a, b) = (ServerId::from_static("a"), ServerId::from_static("b"));
        servers.set_expected(&HashSet::from([a.clone(), b.clone()]));
        servers.set_expected(&HashSet::from([a.clone()]));
        assert!(servers.is_expected(&a));
        assert!(!servers.is_expected(&b));
        assert!(servers.get(&b).is_none());
    }
}
