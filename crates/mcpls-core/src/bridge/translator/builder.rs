//! The only way to construct a [`Translator`]: everything that must be set
//! before the translator is shared goes through [`TranslatorBuilder`], and
//! [`TranslatorBuilder::build`] hands out the shared handle with the
//! translator's own self handle already in place.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::{Mutex, Semaphore};

use super::watching::FileWatchWiring;
use super::{EntryServers, NotificationWiring, Translator};
use crate::bridge::state::ResourceLimits;
use crate::bridge::{NotificationCache, WorkspaceRoots};
use crate::config::{
    FilePattern, IndexingReadyTimeoutSecs, LanguageMap, ServerId, ServerStartConcurrency,
    ToolRouter, WorkspaceTrust,
};
use crate::error::ServerSpawnFailure;
use crate::redaction::Redactions;

/// Collects the single-owner setup of a [`Translator`].
///
/// The builder has no request methods: nothing can be served, started or
/// stopped until [`Self::build`] has produced the shared translator, so a
/// translator is never used before its collaborators are in place.
///
/// # Examples
///
/// ```
/// use mcpls_core::bridge::{Translator, WorkspaceRoots};
///
/// let translator = Translator::builder()
///     .with_workspace_roots(WorkspaceRoots::default())
///     .build();
/// assert_eq!(std::sync::Arc::strong_count(&translator), 1);
/// ```
#[derive(Debug)]
#[must_use = "a builder does nothing until `build` is called"]
pub struct TranslatorBuilder {
    translator: Translator,
}

impl TranslatorBuilder {
    pub(super) fn new() -> Self {
        Self {
            translator: Translator::unshared(),
        }
    }

    /// Set the workspace roots for path validation.
    ///
    /// Mandatory for any embedder that will serve path-taking requests:
    /// leaving `roots` empty (or never calling this) makes every such
    /// operation reject with `Error::NoWorkspaceRoots` instead of allowing
    /// unrestricted access.
    pub fn with_workspace_roots(mut self, roots: WorkspaceRoots) -> Self {
        self.translator.workspace_roots = roots;
        self
    }

    /// Give the translator a handle to the shared diagnostics cache, so the
    /// respawn path can invalidate a respawned server's stale entries.
    ///
    /// `serve_with` passes the same `Arc<Mutex<NotificationCache>>` used by
    /// the notification pump tasks.
    pub fn with_notification_cache(mut self, cache: Arc<Mutex<NotificationCache>>) -> Self {
        self.translator.notification_cache = Some(cache);
        self
    }

    /// Give the translator the secrets of every configured server.
    pub(crate) fn with_startup_redactions(mut self, redactions: Arc<Redactions>) -> Self {
        self.translator.startup_redactions = redactions;
        self
    }

    /// Override the bound a routed request waits for the server to report
    /// indexing readiness, in place of the built-in
    /// `navigation::INDEXING_READY_TIMEOUT` default.
    ///
    /// `serve()` wires this from `workspace.indexing_ready_timeout_seconds`,
    /// whose type already bounds it.
    pub const fn with_indexing_ready_timeout(mut self, timeout: IndexingReadyTimeoutSecs) -> Self {
        self.translator.indexing_ready_timeout = timeout.as_duration();
        self
    }

    /// Replaces [`super::positioned::COLD_WINDOW`], which tests that do not
    /// measure it set to zero.
    #[cfg(test)]
    pub(crate) const fn with_cold_window(mut self, window: std::time::Duration) -> Self {
        self.translator.cold_window = window;
        self
    }

    /// Sets the workspace trust mode.
    pub(crate) fn with_workspace_trust(mut self, trust: WorkspaceTrust) -> Self {
        self.translator.workspace_trust = trust;
        self
    }

    /// Install the per-tool routing table built from the applicable configs.
    pub fn with_router(mut self, router: ToolRouter) -> Self {
        let router = Arc::new(router);
        self.translator.configured_router = Arc::clone(&router);
        self.translator.router = Arc::new(StdMutex::new(router));
        self
    }

    /// Says which servers `per_root` entries run and under which ids entries
    /// are known.
    pub(crate) fn with_entry_servers(
        mut self,
        split: HashSet<ServerId>,
        aliases: HashMap<ServerId, Vec<ServerId>>,
    ) -> Self {
        self.translator.entry_servers = EntryServers { split, aliases };
        self
    }

    /// Bounds how many servers a workspace symbol search starts at once.
    pub(crate) fn with_max_concurrent_server_starts(
        mut self,
        limit: ServerStartConcurrency,
    ) -> Self {
        self.translator.search_starts = Arc::new(Semaphore::new(limit.get()));
        self
    }

    /// Configure the `file_patterns` reported by no-server-for-language errors.
    pub fn with_file_patterns(mut self, patterns: impl IntoIterator<Item = FilePattern>) -> Self {
        self.translator.file_patterns = patterns.into_iter().collect();
        self
    }

    /// Configure the file extension and name mappings.
    ///
    /// Sets the language map and updates the document tracker to use the same
    /// mappings for language detection. A plain extension-to-language
    /// `HashMap` is accepted too.
    pub fn with_extensions(mut self, language_map: impl Into<LanguageMap>) -> Self {
        self.translator.language_map = Arc::new(language_map.into());
        self.translator.rebuild_document_tracker();
        self
    }

    /// Configure resource limits (max open documents, max file size) for the
    /// document tracker.
    ///
    /// May be called before or after [`Self::with_extensions`]: each rebuilds
    /// the document tracker from the current values of both inputs.
    pub fn with_resource_limits(mut self, limits: ResourceLimits) -> Self {
        self.translator.resource_limits = limits;
        self.translator.rebuild_document_tracker();
        self
    }

    /// Mark the servers that are expected (configured and applicable) but may
    /// still be initializing in the background.
    pub fn with_expected_servers(self, servers: HashSet<ServerId>) -> Self {
        self.translator.set_expected_servers(servers);
        self
    }

    /// Record the servers untrusted-workspace mode refused to start.
    pub(crate) fn with_refusals(self, refused: &[ServerSpawnFailure]) -> Self {
        self.translator.record_refusals(refused);
        self
    }

    /// How a restarted or on-demand server gets its diagnostics pump.
    ///
    /// Without it the translator never starts a server: an on-demand start
    /// and a restart report that they cannot run.
    pub fn with_notification_wiring(mut self, wiring: Arc<dyn NotificationWiring>) -> Self {
        self.translator.wiring = Some(wiring);
        self
    }

    /// Turns file watching on: the signal the connections raise and how a
    /// request flushes pending changes. Without it, watching is off.
    pub(crate) fn with_file_watching(mut self, watching: FileWatchWiring) -> Self {
        let FileWatchWiring { signal, flush } = watching;
        self.translator.watch_signal = Some(signal);
        self.translator.change_flush = Some(flush);
        self
    }

    /// Finishes the setup and shares the translator.
    ///
    /// The translator's self handle, which the tasks that start and stop
    /// servers upgrade, is set by construction, so it is never empty.
    pub fn build(self) -> Arc<Translator> {
        Arc::new_cyclic(|myself| {
            let mut translator = self.translator;
            translator.myself = myself.clone();
            translator
        })
    }
}

#[cfg(test)]
impl Translator {
    /// Test-only: runs `configure` over a translator no one else holds yet,
    /// for fixtures that register a fake server before the test knows its
    /// remaining setup.
    ///
    /// # Panics
    ///
    /// Panics when the translator is already shared, or when a `Weak` to it
    /// besides its own self handle exists, which would dangle after the rebuild.
    pub(crate) fn reconfigured(
        self: Arc<Self>,
        configure: impl FnOnce(TranslatorBuilder) -> TranslatorBuilder,
    ) -> Arc<Self> {
        assert_eq!(
            Arc::weak_count(&self),
            1,
            "a reconfigured translator must have no Weak handle besides its own"
        );
        let translator =
            Arc::try_unwrap(self).expect("a reconfigured translator must not be shared yet");
        configure(TranslatorBuilder { translator }).build()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn build_sets_the_self_handle() {
        let translator = Translator::builder().build();
        assert!(Arc::ptr_eq(
            &translator.myself.upgrade().unwrap(),
            &translator
        ));
    }

    #[test]
    fn reconfigured_keeps_the_self_handle_pointing_at_the_new_allocation() {
        let translator = Translator::builder()
            .build()
            .reconfigured(|builder| builder);
        assert!(Arc::ptr_eq(
            &translator.myself.upgrade().unwrap(),
            &translator
        ));
    }

    #[test]
    #[should_panic(expected = "no Weak handle besides its own")]
    fn reconfigured_refuses_a_translator_with_an_outside_weak_handle() {
        let translator = Translator::builder().build();
        let _outside = Arc::downgrade(&translator);
        let _ = translator.reconfigured(|builder| builder);
    }
}
