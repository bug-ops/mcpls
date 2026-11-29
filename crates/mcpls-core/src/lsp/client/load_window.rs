//! Reader-side view of whether one connection's server is loading.
//!
//! The message loop feeds it in the order frames arrive, so every frame that
//! precedes a response is visible to the request that response completes. The
//! diagnostics pump's indexing tracker cannot give that guarantee: it runs
//! behind a channel.
//!
//! It watches `$/progress` work and `experimental/serverStatus`; once a status
//! reading was seen, progress frames only keep that reading fresh.

use std::collections::HashMap;
use std::pin::pin;
use std::sync::{Mutex as StdMutex, OnceLock};

use lsp_types::{ProgressParams, ProgressToken};
use tokio::sync::Notify;
use tokio::time::{Instant, timeout_at};

use crate::bridge::INDEXING_STALENESS_BOUND;
use crate::lsp::types::{
    LspNotification, PROGRESS_OPEN_CAP, PROGRESS_TOKEN_MAX_LEN, ProgressKind, ServerStatusReading,
};
use crate::util::lock_std;

/// A point in the order of loads begun.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressMark(u64);

/// What keeps open work counting as open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadBasis {
    /// A token counts from its `begin`, a loading status from its own frame;
    /// later reports do not extend either.
    Begun,
    /// A token counts from its last `begin` or `report`, a loading status from
    /// the last status or `$/progress` frame.
    Active,
}

/// When the cold window of a connection starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColdAnchor {
    /// `initialized` has not been written yet.
    Pending,
    /// When `initialized` was written.
    Since(Instant),
}

/// The load activity of one connection.
#[derive(Debug, Default)]
pub struct LoadWindow {
    state: StdMutex<State>,
    ended: Notify,
    initialized: OnceLock<Instant>,
}

#[derive(Debug, Default)]
struct State {
    loads_begun: u64,
    open: HashMap<ProgressToken, TokenTimes>,
    status: Option<Status>,
    /// When the last status or `$/progress` frame was read.
    last_activity: Option<Instant>,
}

#[derive(Debug, Clone, Copy)]
struct TokenTimes {
    began: Instant,
    /// The last `begin` or `report`.
    refreshed: Instant,
}

#[derive(Debug, Clone, Copy)]
struct Status {
    reading: ServerStatusReading,
    read: Instant,
}

/// Whether work last seen at `at` still counts as open.
fn is_live(at: Instant) -> bool {
    at.elapsed() < INDEXING_STALENESS_BOUND
}

impl State {
    /// When the open work on `basis` stops counting; `None` when none is open.
    fn stale_at(&self, basis: LoadBasis) -> Option<Instant> {
        let latest = match self.status {
            Some(Status {
                reading: ServerStatusReading::Ready,
                ..
            }) => None,
            Some(Status { read, .. }) => Some(match basis {
                LoadBasis::Begun => read,
                LoadBasis::Active => self.last_activity.unwrap_or(read),
            })
            .filter(|at| is_live(*at)),
            None => self
                .open
                .values()
                .map(|times| match basis {
                    LoadBasis::Begun => times.began,
                    LoadBasis::Active => times.refreshed,
                })
                .filter(|at| is_live(*at))
                .max(),
        };
        latest.and_then(|at| at.checked_add(INDEXING_STALENESS_BOUND))
    }

    /// Records one `$/progress` frame; returns whether open work may have ended.
    fn observe_progress(&mut self, params: &ProgressParams) -> bool {
        let Some(kind) = ProgressKind::from_value(&params.value) else {
            return false;
        };
        if let ProgressToken::String(token) = &params.token
            && token.len() > PROGRESS_TOKEN_MAX_LEN
        {
            return false;
        }
        let now = Instant::now();
        self.last_activity = Some(now);
        match kind {
            ProgressKind::Begin => {
                if self.status.is_none() {
                    self.loads_begun = self.loads_begun.saturating_add(1);
                }
                if self.open.len() >= PROGRESS_OPEN_CAP {
                    self.open.retain(|_, times| is_live(times.refreshed));
                }
                if self.open.len() < PROGRESS_OPEN_CAP || self.open.contains_key(&params.token) {
                    let times = TokenTimes {
                        began: now,
                        refreshed: now,
                    };
                    self.open.insert(params.token.clone(), times);
                }
                false
            }
            ProgressKind::Report => {
                if let Some(times) = self.open.get_mut(&params.token) {
                    times.refreshed = now;
                }
                false
            }
            ProgressKind::End => self.open.remove(&params.token).is_some(),
        }
    }

    /// Records a status reading; returns whether open work may have ended.
    fn observe_status(&mut self, reading: ServerStatusReading) -> bool {
        let now = Instant::now();
        self.last_activity = Some(now);
        let was_loading = self
            .status
            .is_some_and(|status| status.reading == ServerStatusReading::Loading);
        if reading == ServerStatusReading::Loading && !was_loading {
            self.loads_begun = self.loads_begun.saturating_add(1);
        }
        self.status = Some(Status { reading, read: now });
        reading == ServerStatusReading::Ready
    }
}

impl LoadWindow {
    /// Records one notification the reader decoded. A `$/progress` frame with
    /// an oversized token has no effect; a `begin` past [`PROGRESS_OPEN_CAP`]
    /// is counted but not stored.
    pub fn observe(&self, notification: &LspNotification) {
        let ended = match notification {
            LspNotification::Progress(params) => lock_std(&self.state).observe_progress(params),
            LspNotification::Other { method, params } => {
                ServerStatusReading::from_notification(method, params.as_ref())
                    .is_some_and(|reading| lock_std(&self.state).observe_status(reading))
            }
            LspNotification::PublishDiagnostics(_)
            | LspNotification::LostPublish(_)
            | LspNotification::LogMessage(_)
            | LspNotification::ShowMessage(_) => false,
        };
        if ended {
            self.ended.notify_waiters();
        }
    }

    /// Anchors the cold window; the first call wins.
    pub fn mark_initialized(&self) {
        self.initialized.get_or_init(Instant::now);
    }

    /// Where the cold window starts.
    pub fn cold_anchor(&self) -> ColdAnchor {
        self.initialized
            .get()
            .map_or(ColdAnchor::Pending, |at| ColdAnchor::Since(*at))
    }

    /// Whether the latest status reading says the server finished loading.
    pub fn reported_ready(&self) -> bool {
        lock_std(&self.state)
            .status
            .is_some_and(|status| status.reading == ServerStatusReading::Ready)
    }

    /// The point after every load begun so far.
    pub fn mark(&self) -> ProgressMark {
        ProgressMark(lock_std(&self.state).loads_begun)
    }

    /// Whether any load began since `mark`.
    pub fn began_since(&self, mark: ProgressMark) -> bool {
        lock_std(&self.state).loads_begun > mark.0
    }

    /// Whether work is still open on `basis`.
    pub fn is_open(&self, basis: LoadBasis) -> bool {
        lock_std(&self.state).stale_at(basis).is_some()
    }

    /// Waits until no work is open on `basis`, up to `deadline`; returns
    /// whether that was reached. A deadline in the past only checks.
    pub async fn wait_idle(&self, deadline: Instant, basis: LoadBasis) -> bool {
        loop {
            // Registered before the check, so an `end` in between still wakes it.
            let mut ended = pin!(self.ended.notified());
            ended.as_mut().enable();
            let Some(stale_at) = lock_std(&self.state).stale_at(basis) else {
                return true;
            };
            // A report may have moved the stale point; the next turn re-reads it.
            let wake = stale_at.min(deadline);
            if timeout_at(wake, ended).await.is_err() && wake == deadline {
                return !self.is_open(basis);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    const BASES: [LoadBasis; 2] = [LoadBasis::Begun, LoadBasis::Active];

    fn frame(token: ProgressToken, kind: &str) -> LspNotification {
        LspNotification::Progress(ProgressParams {
            token,
            value: serde_json::json!({ "kind": kind }),
        })
    }

    fn begin(token: i32) -> LspNotification {
        frame(ProgressToken::Int(token), "begin")
    }

    fn report(token: i32) -> LspNotification {
        frame(ProgressToken::Int(token), "report")
    }

    fn end(token: i32) -> LspNotification {
        frame(ProgressToken::Int(token), "end")
    }

    fn status(quiescent: bool) -> LspNotification {
        LspNotification::Other {
            method: "experimental/serverStatus".into(),
            params: Some(serde_json::json!({ "quiescent": quiescent })),
        }
    }

    #[test]
    fn a_closed_pair_counts_as_begun_but_not_open() {
        let window = LoadWindow::default();
        let mark = window.mark();

        window.observe(&begin(1));
        window.observe(&end(1));

        assert!(window.began_since(mark));
        assert!(BASES.iter().all(|basis| !window.is_open(*basis)));
        assert!(!window.began_since(window.mark()));
    }

    #[test]
    fn a_token_begun_before_the_mark_is_open_but_not_begun_since() {
        let window = LoadWindow::default();
        window.observe(&begin(1));
        let mark = window.mark();

        assert!(!window.began_since(mark));
        assert!(BASES.iter().all(|basis| window.is_open(*basis)));
    }

    #[test]
    fn an_oversized_token_has_no_effect() {
        let window = LoadWindow::default();
        let mark = window.mark();

        let token = ProgressToken::String("x".repeat(PROGRESS_TOKEN_MAX_LEN + 1));
        window.observe(&frame(token, "begin"));

        assert!(!window.began_since(mark));
        assert!(!window.is_open(LoadBasis::Active));
    }

    #[test]
    fn a_token_past_the_cap_is_counted_but_not_stored() {
        let window = LoadWindow::default();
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
    async fn a_report_extends_the_active_basis_only() {
        let window = LoadWindow::default();
        window.observe(&begin(1));
        tokio::time::advance(Duration::from_secs(50)).await;
        window.observe(&report(1));
        tokio::time::advance(Duration::from_secs(20)).await;

        assert!(!window.is_open(LoadBasis::Begun));
        assert!(window.is_open(LoadBasis::Active));

        tokio::time::advance(INDEXING_STALENESS_BOUND).await;
        assert!(!window.is_open(LoadBasis::Active));
    }

    #[test]
    fn a_report_for_a_token_that_is_not_open_is_ignored() {
        let window = LoadWindow::default();

        window.observe(&report(1));

        assert!(!window.is_open(LoadBasis::Active));
        assert!(!window.began_since(ProgressMark(0)));
    }

    #[test]
    fn once_a_status_was_read_progress_tokens_do_not_count() {
        let window = LoadWindow::default();
        window.observe(&begin(1));
        window.observe(&status(true));

        assert!(window.reported_ready());
        let mark = window.mark();
        window.observe(&begin(2));

        assert!(!window.began_since(mark));
        assert!(BASES.iter().all(|basis| !window.is_open(*basis)));
    }

    #[test]
    fn a_loading_status_counts_as_a_load_and_a_quiescent_one_ends_it() {
        let window = LoadWindow::default();
        let mark = window.mark();

        window.observe(&status(false));
        assert!(window.began_since(mark));
        assert!(BASES.iter().all(|basis| window.is_open(*basis)));
        assert!(!window.reported_ready());

        window.observe(&status(true));
        assert!(BASES.iter().all(|basis| !window.is_open(*basis)));
    }

    #[tokio::test(start_paused = true)]
    async fn progress_keeps_a_loading_status_fresh_on_the_active_basis_only() {
        let window = LoadWindow::default();
        window.observe(&status(false));
        tokio::time::advance(Duration::from_secs(50)).await;
        window.observe(&report(1));
        tokio::time::advance(Duration::from_secs(20)).await;

        assert!(!window.is_open(LoadBasis::Begun));
        assert!(window.is_open(LoadBasis::Active));
    }

    #[test]
    fn a_missing_anchor_is_pending_and_the_first_mark_wins() {
        let window = LoadWindow::default();
        assert_eq!(window.cold_anchor(), ColdAnchor::Pending);

        window.mark_initialized();
        let first = window.cold_anchor();
        window.mark_initialized();

        assert_ne!(first, ColdAnchor::Pending);
        assert_eq!(window.cold_anchor(), first);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_idle_returns_once_the_token_ends() {
        let window = Arc::new(LoadWindow::default());
        window.observe(&begin(1));
        let ender = Arc::clone(&window);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            ender.observe(&end(1));
        });
        let started = Instant::now();

        let deadline = started + Duration::from_secs(30);
        assert!(window.wait_idle(deadline, LoadBasis::Active).await);
        assert_eq!(started.elapsed(), Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn wait_idle_returns_once_the_last_token_goes_stale() {
        let window = LoadWindow::default();
        window.observe(&begin(1));
        tokio::time::advance(
            INDEXING_STALENESS_BOUND
                .checked_sub(Duration::from_secs(1))
                .unwrap(),
        )
        .await;
        let started = Instant::now();

        let deadline = started + Duration::from_secs(30);
        assert!(window.wait_idle(deadline, LoadBasis::Begun).await);
        assert_eq!(started.elapsed(), Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn wait_idle_gives_up_at_the_deadline_and_stale_tokens_count_as_closed() {
        let window = LoadWindow::default();
        window.observe(&begin(1));

        let reached = window
            .wait_idle(Instant::now() + Duration::from_secs(5), LoadBasis::Active)
            .await;
        assert!(!reached);

        tokio::time::advance(INDEXING_STALENESS_BOUND).await;
        assert!(!window.is_open(LoadBasis::Active));
    }
}
