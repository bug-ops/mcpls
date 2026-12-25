//! The translator's side of file watching: which connections want changes,
//! what happens to open documents when files change, and the flush a request
//! waits for so a server hears of a change before it is asked about it.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::time::{Instant, timeout, timeout_at};
use tracing::{debug, warn};

use super::Translator;
use super::routing::PreparedDocument;
use crate::bridge::state::{Forget, Saves};
use crate::bridge::{Access, ClientPath};
use crate::config::ServerId;
use crate::error::{BackgroundTask, Error, ErrorChain};
use crate::lsp::watched_files::WatchSignal;
use crate::lsp::{ConnectionId, LspClient};
use crate::util::{deadline_after, lock_std, on_blocking_pool};

/// Longest a request waits for the pending file changes to be sent.
const FLUSH_BUDGET: Duration = Duration::from_millis(250);

/// Longest a read over every server waits for their documents to be resynced.
const WORKSPACE_RESYNC_BUDGET: Duration = Duration::from_secs(2);

/// What one resync of a tracked document came to.
enum Probed {
    /// The server has the file's content.
    Synced(Box<PreparedDocument>),
    /// The file is gone.
    Gone,
    /// The document was evicted or closed since it was listed.
    Untracked,
    /// The content cannot be sent, but the server may read the file itself.
    Unsendable,
    /// The server keeps what it was last told.
    Behind,
}

/// Whether every document a server has open holds what the disk does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Refreshed {
    /// The server can be trusted to answer from the files.
    Current,
    /// The server may hold old content of this file, among others.
    Behind(PathBuf),
}

/// Sends the pending file changes to some connections.
///
/// Implementors return once every change seen before the call was handed to
/// the connections in `targets`, or at `deadline`, and never wait on any
/// other connection.
pub trait ChangeFlush: Send + Sync + std::fmt::Debug {
    /// Flushes to `targets`.
    fn flush<'a>(&'a self, targets: &'a [ConnectionId], deadline: Instant) -> BoxFuture<'a, ()>;
}

/// What turns file watching on for a translator: the signal the connections
/// raise and the flush a request waits for.
#[derive(Debug, Clone)]
pub struct FileWatchWiring {
    pub(super) signal: WatchSignal,
    pub(super) flush: Arc<dyn ChangeFlush>,
}

impl FileWatchWiring {
    /// Wires `signal` and `flush`.
    pub fn new(signal: WatchSignal, flush: Arc<dyn ChangeFlush>) -> Self {
        Self { signal, flush }
    }
}

/// What a tracked `path` that could not be resynced is: [`Probed::Gone`] once
/// it names no file (missing, under a non-directory, or now a directory).
async fn unreadable(path: &Path) -> Probed {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.is_dir() => Probed::Gone,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Probed::Gone
        }
        _ => Probed::Behind,
    }
}

impl Translator {
    /// Tells the watcher the set of running servers changed.
    pub(super) fn raise_watch_signal(&self) {
        if let Some(signal) = &self.watch_signal {
            signal.raise();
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
        if let Some(flush) = &self.change_flush {
            let deadline = deadline_after(Instant::now(), FLUSH_BUDGET);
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
            let probe = self.probe_resync(server, client, path);
            if timeout(client.request_timeout(), probe).await.is_err() {
                debug!("timed out resyncing a changed document");
            }
        }
    }

    /// Brings `server`'s copy of the tracked file at `path` up to date.
    async fn probe_resync(&self, server: &ServerId, client: &LspClient, path: &Path) -> Probed {
        let Ok(client_path) = ClientPath::try_from(path.to_path_buf()) else {
            return Probed::Behind;
        };
        let validated = match self.validate_path(&client_path).await {
            Ok(validated) if validated.as_path() == path => validated,
            // The path now leads to another file inside the roots, so the
            // server reads nothing outside them when it follows the link.
            Ok(_) => return Probed::Unsendable,
            Err(error) => {
                debug!(error = %ErrorChain(&error), "a tracked file no longer validates");
                return unreadable(path).await;
            }
        };
        let opened = self
            .open_prepared(
                server.clone(),
                client.clone(),
                &validated,
                Access::Probe,
                None,
            )
            .await;
        match opened {
            Ok(doc) => Probed::Synced(Box::new(doc)),
            Err(Error::NotUtf8 { .. } | Error::FileSizeLimitExceeded(_)) => Probed::Unsendable,
            Err(Error::DocumentNotFound(_)) => Probed::Untracked,
            Err(error) => {
                debug!(error = %ErrorChain(&error), "could not resync a changed document");
                unreadable(path).await
            }
        }
    }

    /// Brings every document `server` has open up to date with the disk before
    /// a request whose answer reads those documents.
    ///
    /// A deleted file is forgotten. A file whose content cannot be sent (not
    /// UTF-8, too large, or now a link to another file inside the roots) is
    /// closed, so the server reads it itself. Anything else, such as a link out
    /// of the roots, a send that fails or `deadline` passing, leaves the server
    /// with what it was last told, which [`Refreshed::Behind`] reports.
    pub(super) async fn refresh_open_documents(
        &self,
        server: &ServerId,
        client: &LspClient,
        saves: Saves,
        deadline: Instant,
    ) -> Refreshed {
        let candidates = self.document_tracker.sync_candidates(server);
        let Some(first) = candidates.first().map(|one| one.path().to_path_buf()) else {
            return Refreshed::Current;
        };
        let stale = on_blocking_pool(BackgroundTask::StaleDocumentCheck, move || {
            candidates
                .into_iter()
                .filter_map(|candidate| candidate.into_stale_path(saves))
                .collect::<Vec<_>>()
        })
        .await;
        let stale = match stale {
            Ok(stale) => stale,
            Err(error) => {
                warn!(error = %ErrorChain(&error), "checking for changed files failed");
                return Refreshed::Behind(first);
            }
        };

        let mut gone = Vec::new();
        let mut unsendable = Vec::new();
        let mut behind = None;
        let mut unchecked = stale.as_slice();
        let pass = async {
            while let Some((path, rest)) = unchecked.split_first() {
                match self.probe_resync(server, client, path).await {
                    Probed::Synced(doc) => {
                        if saves == Saves::Announce
                            && self.document_tracker.is_unsaved(path, server)
                        {
                            self.send_did_save(&doc).await;
                        }
                    }
                    Probed::Gone => gone.push(path.clone()),
                    // Its `didClose` must reach the server before the request.
                    Probed::Untracked => self.flush_pending_closes().await,
                    Probed::Unsendable => unsendable.push(path.clone()),
                    Probed::Behind => behind = Some(path.clone()),
                }
                unchecked = rest;
            }
        };
        if timeout_at(deadline, pass).await.is_err() {
            warn!("timed out resyncing changed documents");
        }
        // Outside the deadline: forgetting a document must not stop half way.
        self.forget_deleted(&gone).await;
        let busy = self.close_documents(&unsendable).await;
        let still_tracked = gone
            .iter()
            .find(|path| self.document_tracker.opening(path).is_some());
        behind
            .or_else(|| unchecked.first().cloned())
            .or(busy)
            .or_else(|| still_tracked.cloned())
            .map_or(Refreshed::Current, Refreshed::Behind)
    }

    /// [`Self::refresh_open_documents`] before one request to `server`: no
    /// saves, bounded by the server's request timeout.
    pub(super) async fn refresh_for_request(
        &self,
        server: &ServerId,
        client: &LspClient,
    ) -> Refreshed {
        let deadline = deadline_after(Instant::now(), client.request_timeout());
        self.refresh_open_documents(server, client, Saves::Withhold, deadline)
            .await
    }

    /// Closes the tracked documents among `paths` in every server, keeping
    /// their cached diagnostics: the files still exist. Returns one that is in
    /// use and so stays open.
    async fn close_documents(&self, paths: &[PathBuf]) -> Option<PathBuf> {
        let mut busy = None;
        for path in paths {
            if matches!(self.document_tracker.forget_vanished(path), Forget::Busy) {
                busy = Some(path.clone());
            }
        }
        if !paths.is_empty() {
            self.flush_pending_closes().await;
        }
        busy
    }

    /// [`Self::refresh_open_documents`] for every server with a live
    /// connection, telling them of saves, for a read of what they report.
    /// Starts no server.
    pub(crate) async fn refresh_all_open_documents(&self) {
        self.prune_vanished_documents().await;
        let running: Vec<(ServerId, LspClient)> = {
            let servers = lock_std(&self.servers);
            servers
                .ids()
                .filter_map(|id| Some((id.clone(), servers.client_ref(id)?.clone())))
                .filter(|(_, client)| !client.is_message_loop_finished())
                .collect()
        };
        let deadline = deadline_after(Instant::now(), WORKSPACE_RESYNC_BUDGET);
        // Bounded by the configured server count.
        futures::future::join_all(running.iter().map(|(server, client)| {
            self.refresh_open_documents(server, client, Saves::Announce, deadline)
        }))
        .await;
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
    use std::sync::Mutex as StdMutex;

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

    /// A document evicted between the listing and the probe leaves the server
    /// reading the file, so it does not count as behind.
    #[tokio::test]
    async fn a_document_closed_since_it_was_listed_is_not_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("closed.rs");
        std::fs::write(&path, "fn a() {}").unwrap();
        let translator = Translator::builder()
            .with_workspace_roots(WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap())
            .build();
        let client = LspClient::new(LspServerConfig::rust_analyzer());
        let path = dunce::canonicalize(path).unwrap();

        let probed = translator
            .probe_resync(&ServerId::from_static("rust"), &client, &path)
            .await;

        assert!(matches!(probed, Probed::Untracked));
    }

    #[tokio::test]
    async fn only_a_connection_with_watchers_waits_for_the_flush() {
        let flush = Arc::new(RecordingFlush::default());
        let translator = Translator::builder()
            .with_file_watching(FileWatchWiring::new(
                WatchSignal::default(),
                Arc::<RecordingFlush>::clone(&flush),
            ))
            .build();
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
