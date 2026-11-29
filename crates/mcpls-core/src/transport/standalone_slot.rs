//! The one standalone GET stream a session may hold.
//!
//! `rmcp` keeps the newest-live stream as primary and up to 32 idle "shadow"
//! streams, each pinning a connection permit (#1008). A session therefore
//! gets a single [`StandaloneSlot`]: opening a stream first revokes the
//! previous one, latest wins.

use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::task::{Context, Poll, Waker};

use futures::Stream;
use rmcp::transport::streamable_http_server::session::ServerSseMessage;

use crate::util::lock_std;

type BoxedStream = Pin<Box<dyn Stream<Item = ServerSseMessage> + Send + Sync>>;

struct State {
    stream: Option<BoxedStream>,
    waker: Option<Waker>,
}

/// A standalone stream that ends as soon as a newer one takes its slot.
pub(super) struct Revocable(Arc<StdMutex<State>>);

impl Stream for Revocable {
    type Item = ServerSseMessage;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut state = lock_std(&self.0);
        let Some(stream) = state.stream.as_mut() else {
            return Poll::Ready(None);
        };
        let polled = stream.as_mut().poll_next(cx);
        if polled.is_pending() {
            state.waker = Some(cx.waker().clone());
        }
        polled
    }
}

/// Drops the inner stream behind `state` at once, then wakes its consumer.
fn revoke(state: &StdMutex<State>) {
    let (stream, waker) = {
        let mut state = lock_std(state);
        (state.stream.take(), state.waker.take())
    };
    drop(stream);
    if let Some(waker) = waker {
        waker.wake();
    }
}

/// The current standalone stream of one session, held weakly so that a
/// disconnected client still drops its receiver on its own.
#[derive(Default)]
pub(super) struct StandaloneSlot(tokio::sync::Mutex<Weak<StdMutex<State>>>);

impl std::fmt::Debug for StandaloneSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StandaloneSlot").finish_non_exhaustive()
    }
}

impl StandaloneSlot {
    /// Revokes the current stream, then runs `open` and installs its stream.
    ///
    /// The old stream is dropped before `open` is polled: `rmcp` makes the new
    /// one primary only if the old receiver is already gone. The slot stays
    /// locked across `open`, so concurrent requests cannot both be live.
    ///
    /// Intended: a failing `open` (or a dropped caller) still ends the previous
    /// stream. `rmcp` rejects a bad `Last-Event-ID` only while replacing a dead
    /// primary, after taking it over, so there is nothing to validate first and
    /// nothing to restore; the client's next GET becomes the primary.
    pub(super) async fn replace<S, E>(
        &self,
        open: impl Future<Output = Result<S, E>>,
    ) -> Result<Revocable, E>
    where
        S: Stream<Item = ServerSseMessage> + Send + Sync + 'static,
    {
        let mut current = self.0.lock().await;
        if let Some(previous) = current.upgrade() {
            revoke(&previous);
        }
        let state = Arc::new(StdMutex::new(State {
            stream: Some(Box::pin(open.await?)),
            waker: None,
        }));
        *current = Arc::downgrade(&state);
        drop(current);
        Ok(Revocable(state))
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use futures::StreamExt as _;

    use super::*;

    struct DropFlag(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn pending_with_flag(
        dropped: &Arc<std::sync::atomic::AtomicBool>,
    ) -> impl Stream<Item = ServerSseMessage> + Send + Sync + 'static {
        let flag = DropFlag(Arc::clone(dropped));
        futures::stream::poll_fn(move |_| {
            let _keep = &flag;
            Poll::Pending
        })
    }

    #[tokio::test]
    async fn test_replace_drops_previous_before_opening_and_ends_it() {
        let slot = StandaloneSlot::default();
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut first = slot
            .replace(async { Ok::<_, Infallible>(pending_with_flag(&dropped)) })
            .await
            .unwrap();
        let waiting = tokio::spawn(async move { first.next().await });
        tokio::task::yield_now().await;

        let _second = slot
            .replace(async {
                assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
                Ok::<_, Infallible>(futures::stream::pending())
            })
            .await
            .unwrap();

        let ended = tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
            .await
            .expect("the revoked stream must be woken")
            .unwrap();
        assert!(ended.is_none());
    }

    #[tokio::test]
    async fn test_dropping_the_stream_drops_its_inner_without_a_replacement() {
        let slot = StandaloneSlot::default();
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stream = slot
            .replace(async { Ok::<_, Infallible>(pending_with_flag(&dropped)) })
            .await
            .unwrap();

        drop(stream);

        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }
}
