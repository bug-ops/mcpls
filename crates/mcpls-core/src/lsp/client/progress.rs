//! Reader-side view of the `$/progress` activity of one connection.
//!
//! The message loop feeds it in the order frames arrive, so every `begin` that
//! precedes a response is visible to the request that response completes. The
//! diagnostics pump's indexing tracker cannot give that guarantee: it runs
//! behind a channel.

use std::collections::HashMap;
use std::pin::pin;
use std::sync::Mutex as StdMutex;

use lsp_types::{ProgressParams, ProgressToken};
use tokio::sync::Notify;
use tokio::time::{Instant, timeout_at};

use crate::bridge::INDEXING_STALENESS_BOUND;
use crate::lsp::types::{PROGRESS_OPEN_CAP, PROGRESS_TOKEN_MAX_LEN, ProgressKind};
use crate::util::lock_std;

/// A point in the order of `begin` frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressMark(u64);

/// Open work-done progress tokens of one connection, and how many `begin`
/// frames it has read.
#[derive(Debug, Default)]
pub struct ProgressWindow {
    state: StdMutex<State>,
    ended: Notify,
}

#[derive(Debug, Default)]
struct State {
    next_begin: u64,
    /// When each open token's `begin` frame was read.
    open: HashMap<ProgressToken, Instant>,
}

/// Whether a token begun at `since` still counts as open.
fn is_live(since: Instant) -> bool {
    since.elapsed() < INDEXING_STALENESS_BOUND
}

impl ProgressWindow {
    /// Records one `$/progress` frame. A frame with an oversized token has no
    /// effect; a `begin` past [`PROGRESS_OPEN_CAP`] is counted but not stored.
    pub(super) fn observe(&self, params: &ProgressParams) {
        let Some(kind) = ProgressKind::from_value(&params.value) else {
            return;
        };
        if let ProgressToken::String(token) = &params.token
            && token.len() > PROGRESS_TOKEN_MAX_LEN
        {
            return;
        }
        let mut state = lock_std(&self.state);
        match kind {
            ProgressKind::Begin => {
                let begin = state.next_begin;
                state.next_begin = begin.saturating_add(1);
                if state.open.len() >= PROGRESS_OPEN_CAP {
                    state.open.retain(|_, since| is_live(*since));
                }
                if state.open.len() < PROGRESS_OPEN_CAP || state.open.contains_key(&params.token) {
                    state.open.insert(params.token.clone(), Instant::now());
                }
            }
            ProgressKind::End => {
                if state.open.remove(&params.token).is_some() {
                    self.ended.notify_waiters();
                }
            }
        }
    }

    /// The point after every `begin` frame read so far.
    pub(crate) fn mark(&self) -> ProgressMark {
        ProgressMark(lock_std(&self.state).next_begin)
    }

    /// Whether any `begin` frame was read since `mark`.
    pub(crate) fn began_since(&self, mark: ProgressMark) -> bool {
        lock_std(&self.state).next_begin > mark.0
    }

    /// Whether any token is still open.
    pub(crate) fn any_open(&self) -> bool {
        self.stale_at().is_some()
    }

    /// When the last open token goes stale; `None` when none is open.
    fn stale_at(&self) -> Option<Instant> {
        lock_std(&self.state)
            .open
            .values()
            .filter(|since| is_live(**since))
            .max()
            .and_then(|since| since.checked_add(INDEXING_STALENESS_BOUND))
    }

    /// Waits until no token is open, up to `deadline`; returns whether that
    /// was reached. A deadline in the past only checks.
    pub(crate) async fn wait_idle(&self, deadline: Instant) -> bool {
        loop {
            // Registered before the check, so an `end` in between still wakes it.
            let mut ended = pin!(self.ended.notified());
            ended.as_mut().enable();
            let Some(stale_at) = self.stale_at() else {
                return true;
            };
            let wake = stale_at.min(deadline);
            if timeout_at(wake, ended).await.is_err() && wake == deadline {
                return !self.any_open();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    fn frame(token: ProgressToken, kind: &str) -> ProgressParams {
        ProgressParams {
            token,
            value: serde_json::json!({ "kind": kind }),
        }
    }

    fn begin(token: i32) -> ProgressParams {
        frame(ProgressToken::Int(token), "begin")
    }

    fn end(token: i32) -> ProgressParams {
        frame(ProgressToken::Int(token), "end")
    }

    #[test]
    fn a_closed_pair_counts_as_begun_but_not_open() {
        let window = ProgressWindow::default();
        let mark = window.mark();

        window.observe(&begin(1));
        window.observe(&end(1));

        assert!(window.began_since(mark));
        assert!(!window.any_open());
        assert!(!window.began_since(window.mark()));
    }

    #[test]
    fn a_token_begun_before_the_mark_is_open_but_not_begun_since() {
        let window = ProgressWindow::default();
        window.observe(&begin(1));
        let mark = window.mark();

        assert!(!window.began_since(mark));
        assert!(window.any_open());
    }

    #[test]
    fn an_oversized_token_has_no_effect() {
        let window = ProgressWindow::default();
        let mark = window.mark();

        let token = ProgressToken::String("x".repeat(PROGRESS_TOKEN_MAX_LEN + 1));
        window.observe(&frame(token, "begin"));

        assert!(!window.began_since(mark));
        assert!(!window.any_open());
    }

    #[test]
    fn a_token_past_the_cap_is_counted_but_not_stored() {
        let window = ProgressWindow::default();
        let cap = i32::try_from(PROGRESS_OPEN_CAP).unwrap();
        for token in 0..cap {
            window.observe(&begin(token));
        }
        let mark = window.mark();

        window.observe(&begin(cap));

        assert!(window.began_since(mark));
        assert_eq!(lock_std(&window.state).open.len(), PROGRESS_OPEN_CAP);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_idle_returns_once_the_token_ends() {
        let window = Arc::new(ProgressWindow::default());
        window.observe(&begin(1));
        let ender = Arc::clone(&window);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            ender.observe(&end(1));
        });
        let started = Instant::now();

        assert!(window.wait_idle(started + Duration::from_secs(30)).await);
        assert_eq!(started.elapsed(), Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn wait_idle_returns_once_the_last_token_goes_stale() {
        let window = ProgressWindow::default();
        window.observe(&begin(1));
        tokio::time::advance(
            INDEXING_STALENESS_BOUND
                .checked_sub(Duration::from_secs(1))
                .unwrap(),
        )
        .await;
        let started = Instant::now();

        assert!(window.wait_idle(started + Duration::from_secs(30)).await);
        assert_eq!(started.elapsed(), Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn wait_idle_gives_up_at_the_deadline_and_stale_tokens_count_as_closed() {
        let window = ProgressWindow::default();
        window.observe(&begin(1));

        let reached = window
            .wait_idle(Instant::now() + Duration::from_secs(5))
            .await;
        assert!(!reached);

        tokio::time::advance(INDEXING_STALENESS_BOUND).await;
        assert!(!window.any_open());
    }
}
