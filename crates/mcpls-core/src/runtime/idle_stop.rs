//! Stops servers that have been idle longer than their
//! `idle_stop_seconds`; the next request that needs one starts it again.
//!
//! A subscription does not keep a server alive: subscribers are told to
//! re-read, which then says the server starts on demand.

use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tracing::error;

use crate::bridge::Translator;
use crate::mcp::SubscriptionRegistry;
use crate::util::PanicMessage;

/// Shortest and longest time between two checks.
const TICK_BOUNDS: (Duration, Duration) = (Duration::from_secs(5), Duration::from_mins(1));

/// A running idle stop: the task and the token that stops it.
#[derive(Debug)]
pub struct IdleStopHandle {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

/// Checks for idle servers a few times per `shortest` bound, until `cancel`
/// fires or the handle is stopped; `None` when no server sets a bound.
pub fn spawn_idle_stop(
    translator: &Arc<Translator>,
    subscriptions: &SubscriptionRegistry,
    shortest: Option<Duration>,
    cancel: &CancellationToken,
) -> Option<IdleStopHandle> {
    let (least, most) = TICK_BOUNDS;
    let period = shortest?.checked_div(4)?.clamp(least, most);
    let stop = cancel.child_token();
    let (translator, subscriptions, ticker_stop) =
        (Arc::clone(translator), subscriptions.clone(), stop.clone());
    let task = tokio::spawn(async move {
        let mut ticks = tokio::time::interval(period);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                () = ticker_stop.cancelled() => return,
                _ = ticks.tick() => {}
            }
            for id in translator.stop_idle_servers().await {
                subscriptions
                    .publish_matching(|uri| {
                        translator.diagnostics_route_for_uri(uri).server_id() == Some(&id)
                    })
                    .await;
            }
        }
    });
    Some(IdleStopHandle { stop, task })
}

/// Stops the checks and waits until the one in progress ended.
pub async fn stop_idle_stop(handle: IdleStopHandle) {
    handle.stop.cancel();
    if let Err(failed) = handle.task.await
        && let Some(panic) = PanicMessage::from_join_error(failed)
    {
        error!(%panic, "idle stop panicked");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use futures::future::BoxFuture;
    use tokio::task::AbortHandle;

    use super::*;
    use crate::bridge::resources::make_uri;
    use crate::bridge::{
        DiagnosticsKey, DiagnosticsRole, NotificationReceivers, NotificationWiring,
    };
    use crate::config::{
        FileExtension, IdleStopSecs, LanguageId, LspServerConfig, ServerId, ToolRouter,
    };
    use crate::lsp::fake_lsp_server_with_config;
    use crate::mcp::{SessionHandle, Target};

    #[derive(Debug)]
    struct SilentWiring;

    impl NotificationWiring for SilentWiring {
        fn spawn_pump(
            &self,
            _id: ServerId,
            _receivers: NotificationReceivers,
            _role: DiagnosticsRole,
        ) -> AbortHandle {
            tokio::spawn(async {}).abort_handle()
        }

        fn publish_invalidated<'a>(&'a self, _cleared: &'a [DiagnosticsKey]) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }

        fn publish_changed<'a>(&'a self, _file: &'a lsp_types::Uri) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_stop_updates_each_subscribed_file_once() {
        let mut config = LspServerConfig::rust_analyzer();
        config.idle_stop_seconds = Some(IdleStopSecs::new(60).unwrap());
        let translator = Arc::new(
            Translator::new()
                .with_extensions(HashMap::from([(
                    FileExtension::from_static("rs"),
                    LanguageId::from_static("rust"),
                )]))
                .with_router(ToolRouter::from_configs([&config]).unwrap()),
        );
        translator.install_self();
        translator.install_wiring(Arc::new(SilentWiring));
        translator.register_server_complete(fake_lsp_server_with_config(config));
        let registry = SubscriptionRegistry::new();
        let session = SessionHandle::new(registry.clone());
        let (tx, mut updates) = tokio::sync::mpsc::channel(8);
        let uri = crate::test_lsp::diagnostics_uri(
            &make_uri(&crate::test_lsp::absolute_path("main.rs")).unwrap(),
        );
        session
            .subscribe_for_test(&uri, Target::Channel(tx))
            .await
            .unwrap();

        let handle = spawn_idle_stop(
            &translator,
            &registry,
            Some(Duration::from_mins(1)),
            &CancellationToken::new(),
        )
        .unwrap();
        tokio::time::sleep(Duration::from_mins(3)).await;

        assert_eq!(updates.try_recv().as_deref(), Ok(uri.as_str()));
        assert!(updates.try_recv().is_err(), "one update per file");
        stop_idle_stop(handle).await;
    }
}
