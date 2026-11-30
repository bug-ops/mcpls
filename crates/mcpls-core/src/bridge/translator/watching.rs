//! The translator's side of file watching: which connections want changes,
//! what happens to open documents when files change, and the flush a request
//! waits for so a server hears of a change before it is asked about it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::time::{Instant, timeout};
use tracing::debug;

use super::Translator;
use crate::bridge::Access;
use crate::config::ServerId;
use crate::error::ErrorChain;
use crate::lsp::watched_files::WatchSignal;
use crate::lsp::{ConnectionId, LspClient};
use crate::util::lock_std;

/// Longest a request waits for the pending file changes to be sent.
const FLUSH_BUDGET: Duration = Duration::from_millis(250);

/// Sends the pending file changes to some connections.
///
/// Implementors return once every change seen before the call was handed to
/// the connections in `targets`, or at `deadline`, and never wait on any
/// other connection.
pub trait ChangeFlush: Send + Sync + std::fmt::Debug {
    /// Flushes to `targets`.
    fn flush<'a>(&'a self, targets: &'a [ConnectionId], deadline: Instant) -> BoxFuture<'a, ()>;
}

impl Translator {
    /// Turns file watching on, returning the signal the connections raise.
    pub(crate) fn enable_file_watching(&self) -> WatchSignal {
        self.watch_signal.get_or_init(WatchSignal::default).clone()
    }

    /// The watch signal, when file watching is on.
    pub(crate) fn watch_signal(&self) -> Option<&WatchSignal> {
        self.watch_signal.get()
    }

    /// Tells the watcher the set of running servers changed.
    pub(super) fn raise_watch_signal(&self) {
        if let Some(signal) = self.watch_signal.get() {
            signal.raise();
        }
    }

    /// Installs how a request flushes pending changes; the first wins.
    pub(crate) fn install_change_flush(&self, flush: std::sync::Arc<dyn ChangeFlush>) {
        if self.change_flush.set(flush).is_err() {
            debug!("change flush already installed");
        }
    }

    /// Sends the pending file changes to `client` before a request to it. A
    /// connection without registered watchers is told of none, so its request
    /// does not wait.
    pub(super) async fn flush_changes(&self, client: &LspClient) {
        if client
            .watch_registry()
            .is_none_or(|registry| registry.is_empty())
        {
            return;
        }
        if let Some(flush) = self.change_flush.get() {
            let deadline = Instant::now();
            let deadline = deadline.checked_add(FLUSH_BUDGET).unwrap_or(deadline);
            flush.flush(&[client.connection_id()], deadline).await;
        }
    }

    /// The canonical workspace roots.
    pub(crate) fn canonical_roots(&self) -> Vec<PathBuf> {
        self.workspace_roots.canonical().to_vec()
    }

    /// The running servers that were offered file watching.
    pub(crate) fn watch_targets(&self) -> Vec<(ServerId, LspClient)> {
        let servers = lock_std(&self.servers);
        servers
            .ids()
            .filter_map(|id| {
                let client = servers.client_ref(id)?;
                client.watch_registry()?;
                Some((id.clone(), client.clone()))
            })
            .collect()
    }

    /// Brings each of `paths` that `server` has open up to date with the disk,
    /// so its `didChange` precedes the report of the change.
    pub(crate) async fn resync_changed(
        &self,
        server: &ServerId,
        client: &LspClient,
        paths: &[&Path],
    ) {
        for path in paths {
            if self.document_tracker.synced_version(path, server).is_none() {
                continue;
            }
            let Some(validated) = self.revalidated(path).await else {
                continue;
            };
            let open = self.open_prepared(
                server.clone(),
                client.clone(),
                &validated,
                Access::Probe,
                None,
            );
            match timeout(client.request_timeout(), open).await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    debug!(error = %ErrorChain(&error), "could not resync a changed document");
                }
                Err(_) => debug!("timed out resyncing a changed document"),
            }
        }
    }

    /// Closes the tracked documents among `paths`, which are gone from disk.
    pub(crate) async fn forget_deleted(&self, paths: &[PathBuf]) {
        if !self.forget_vanished_documents(paths).await.is_empty() {
            self.flush_pending_closes().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex as StdMutex};

    use serde_json::json;

    use super::*;
    use crate::bridge::WorkspaceRoots;
    use crate::config::LspServerConfig;
    use crate::lsp::watched_files::WatchRegistry;

    #[derive(Debug, Default)]
    struct RecordingFlush(StdMutex<Vec<ConnectionId>>);

    impl ChangeFlush for RecordingFlush {
        fn flush<'a>(
            &'a self,
            targets: &'a [ConnectionId],
            _deadline: Instant,
        ) -> BoxFuture<'a, ()> {
            lock_std(&self.0).extend_from_slice(targets);
            Box::pin(async {})
        }
    }

    #[tokio::test]
    async fn only_a_connection_with_watchers_waits_for_the_flush() {
        let translator = Translator::new();
        let flush = Arc::new(RecordingFlush::default());
        translator.install_change_flush(Arc::<RecordingFlush>::clone(&flush));
        let unoffered = LspClient::new(LspServerConfig::rust_analyzer());
        let registry = Arc::new(WatchRegistry::new(
            WorkspaceRoots::default(),
            WatchSignal::default(),
        ));
        let offered =
            LspClient::new(LspServerConfig::pyright()).with_watch_registry(Arc::clone(&registry));

        translator.flush_changes(&unoffered).await;
        translator.flush_changes(&offered).await;
        assert!(lock_std(&flush.0).is_empty());

        registry
            .register(Some(&json!({"registrations": [{
                "id": "a",
                "method": "workspace/didChangeWatchedFiles",
                "registerOptions": {"watchers": [{"globPattern": "**/*"}]},
            }]})))
            .unwrap();
        translator.flush_changes(&offered).await;

        assert_eq!(*lock_std(&flush.0), [offered.connection_id()]);
    }
}
