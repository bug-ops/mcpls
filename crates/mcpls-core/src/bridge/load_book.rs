//! Bookkeeping of one connection's `$/progress` work and `serverStatus` readings.
//!
//! [`IndexingTracker`](crate::bridge::indexing::IndexingTracker) (fed by the diagnostics pump) and
//! `LoadWindow` (fed by the reader loop) read the same frames of a server.
//! They differ in policy, not in bookkeeping, so the open-token table, the
//! token bound, the cap, the staleness bound and the status precedence live
//! here once; each consumer picks only its [`Eviction`].

use std::collections::HashMap;

use lsp_types::ProgressToken;
use tokio::time::Instant;

use super::INDEXING_STALENESS_BOUND;
use crate::lsp::types::{
    PROGRESS_OPEN_CAP, PROGRESS_TOKEN_MAX_LEN, ProgressKind, ServerStatusReading,
};

/// Which time of a token decides whether its work still counts as open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenAge {
    /// A token counts from its `begin`; a loading status from its own frame.
    Began,
    /// A token counts from its last `begin` or `report`; a loading status from
    /// the last status or `$/progress` frame.
    Refreshed,
}

/// When a [`LoadBook`] drops open tokens whose work went stale.
///
/// Each variant fixes the [`TokenAge`] it evicts by, so a consumer cannot pair
/// a cadence with the wrong age. [`LoadBook::stale_at`] is a read and takes the
/// caller's age.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Eviction {
    /// On every accepted frame, by the token's `begin`: a lost `end` cannot
    /// outlive the bound however busy the connection stays.
    EveryFrame,
    /// Only when a `begin` finds the table at the cap, by the token's last
    /// `begin` or `report`: work that keeps reporting stays open.
    AtCap,
}

impl Eviction {
    const fn age(self) -> TokenAge {
        match self {
            Self::EveryFrame => TokenAge::Began,
            Self::AtCap => TokenAge::Refreshed,
        }
    }
}

/// What a `$/progress` frame did to a [`LoadBook`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observed {
    /// An oversized token: the frame had no effect.
    Rejected,
    /// A `begin`.
    Begun {
        /// Whether no token was open when it arrived (after eviction).
        was_empty: bool,
        /// Whether the token is stored; false when the table is at the cap.
        stored: bool,
    },
    /// A `report`.
    Reported,
    /// An `end`.
    Ended {
        /// Whether the token was open.
        was_open: bool,
    },
}

#[derive(Debug, Clone, Copy)]
struct TokenTimes {
    began: Instant,
    refreshed: Instant,
}

impl TokenTimes {
    const fn at(self, age: TokenAge) -> Instant {
        match age {
            TokenAge::Began => self.began,
            TokenAge::Refreshed => self.refreshed,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Status {
    reading: ServerStatusReading,
    read: Instant,
}

/// Whether work last seen at `at` still counts as open.
pub fn is_live(at: Instant) -> bool {
    at.elapsed() < INDEXING_STALENESS_BOUND
}

/// The open `$/progress` tokens and the last status reading of one connection.
#[derive(Debug, Clone)]
pub struct LoadBook {
    eviction: Eviction,
    open: HashMap<ProgressToken, TokenTimes>,
    status: Option<Status>,
    /// When the last status or accepted `$/progress` frame was read.
    last_activity: Option<Instant>,
}

impl LoadBook {
    /// An empty book evicting as `eviction` says.
    pub fn new(eviction: Eviction) -> Self {
        Self {
            eviction,
            open: HashMap::new(),
            status: None,
            last_activity: None,
        }
    }

    /// Whether a frame of `token` is looked at at all: a `ProgressToken::String`
    /// longer than [`PROGRESS_TOKEN_MAX_LEN`] is not, so the cap cannot be
    /// multiplied into unbounded memory.
    pub const fn admits(token: &ProgressToken) -> bool {
        !matches!(token, ProgressToken::String(text) if text.len() > PROGRESS_TOKEN_MAX_LEN)
    }

    /// Records one `$/progress` frame.
    ///
    /// A `ProgressToken::String` longer than [`PROGRESS_TOKEN_MAX_LEN`] is
    /// never stored and leaves the book untouched. A `begin` beyond
    /// [`PROGRESS_OPEN_CAP`] open tokens is not stored either, unless its token
    /// is already open.
    pub fn observe_progress(
        &mut self,
        token: &ProgressToken,
        kind: ProgressKind,
        now: Instant,
    ) -> Observed {
        if !Self::admits(token) {
            return Observed::Rejected;
        }
        self.last_activity = Some(now);
        if self.eviction == Eviction::EveryFrame {
            self.evict_stale();
        }
        match kind {
            ProgressKind::Begin => self.begin(token, now),
            ProgressKind::Report => {
                if let Some(times) = self.open.get_mut(token) {
                    times.refreshed = now;
                }
                Observed::Reported
            }
            ProgressKind::End => Observed::Ended {
                was_open: self.open.remove(token).is_some(),
            },
        }
    }

    fn begin(&mut self, token: &ProgressToken, now: Instant) -> Observed {
        if self.eviction == Eviction::AtCap && self.open.len() >= PROGRESS_OPEN_CAP {
            self.evict_stale();
        }
        let was_empty = self.open.is_empty();
        let stored = self.open.len() < PROGRESS_OPEN_CAP || self.open.contains_key(token);
        if stored {
            let times = TokenTimes {
                began: now,
                refreshed: now,
            };
            self.open.insert(token.clone(), times);
        }
        Observed::Begun { was_empty, stored }
    }

    fn evict_stale(&mut self) {
        let age = self.eviction.age();
        self.open.retain(|_, times| is_live(times.at(age)));
    }

    /// Records a status reading; returns whether it started a load, that is a
    /// `Loading` reading after anything but `Loading`.
    pub fn observe_status(&mut self, reading: ServerStatusReading, now: Instant) -> bool {
        self.last_activity = Some(now);
        let started = reading == ServerStatusReading::Loading && !self.reports_loading();
        self.status = Some(Status { reading, read: now });
        started
    }

    fn reports_loading(&self) -> bool {
        self.status
            .is_some_and(|status| status.reading == ServerStatusReading::Loading)
    }

    /// Whether a status reading was ever read; once so, progress frames only
    /// keep it fresh.
    pub const fn has_status(&self) -> bool {
        self.status.is_some()
    }

    /// Whether the latest status reading says the server finished loading.
    pub fn reported_ready(&self) -> bool {
        self.status
            .is_some_and(|status| status.reading == ServerStatusReading::Ready)
    }

    /// Whether no token is stored.
    pub fn is_empty(&self) -> bool {
        self.open.is_empty()
    }

    /// Whether the table holds [`PROGRESS_OPEN_CAP`] tokens, so it no longer
    /// tells which work is open.
    pub fn is_full(&self) -> bool {
        self.open.len() >= PROGRESS_OPEN_CAP
    }

    /// Drops every stored token.
    pub fn clear_open(&mut self) {
        self.open.clear();
    }

    /// When the work open on `age` stops counting; `None` when none is open.
    ///
    /// A status reading outranks the tokens: `Ready` means nothing is open and
    /// `Loading` is open until the bound after its own frame (or, on
    /// [`TokenAge::Refreshed`], after the last frame of any kind).
    pub fn stale_at(&self, age: TokenAge) -> Option<Instant> {
        let latest = match self.status {
            Some(Status {
                reading: ServerStatusReading::Ready,
                ..
            }) => None,
            Some(Status { read, .. }) => Some(match age {
                TokenAge::Began => read,
                TokenAge::Refreshed => self.last_activity.unwrap_or(read),
            })
            .filter(|at| is_live(*at)),
            None => self.latest_live_on(age),
        };
        latest.and_then(|at| at.checked_add(INDEXING_STALENESS_BOUND))
    }

    /// The most recent time of a stored token that is still live on the age
    /// this book evicts by.
    pub fn latest_live_token(&self) -> Option<Instant> {
        self.latest_live_on(self.eviction.age())
    }

    fn latest_live_on(&self, age: TokenAge) -> Option<Instant> {
        self.open
            .values()
            .map(|times| times.at(age))
            .filter(|at| is_live(*at))
            .max()
    }

    /// The stored tokens, for assertions on what a book holds.
    #[cfg(test)]
    pub fn open_tokens(&self) -> std::collections::HashSet<ProgressToken> {
        self.open.keys().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn int(token: i32) -> ProgressToken {
        ProgressToken::Int(token)
    }

    fn feed(book: &mut LoadBook, token: i32, kind: ProgressKind) -> Observed {
        book.observe_progress(&int(token), kind, Instant::now())
    }

    const BOTH: [Eviction; 2] = [Eviction::EveryFrame, Eviction::AtCap];

    #[tokio::test(start_paused = true)]
    async fn an_oversized_token_is_never_stored_and_leaves_no_trace() {
        for eviction in BOTH {
            let mut book = LoadBook::new(eviction);
            let long = ProgressToken::String("x".repeat(PROGRESS_TOKEN_MAX_LEN + 1));

            let seen = book.observe_progress(&long, ProgressKind::Begin, Instant::now());

            assert_eq!(seen, Observed::Rejected);
            assert!(book.is_empty());
            assert!(book.stale_at(TokenAge::Refreshed).is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_begin_at_the_cap_is_not_stored_unless_its_token_is_open() {
        for eviction in BOTH {
            let mut book = LoadBook::new(eviction);
            let cap = i32::try_from(PROGRESS_OPEN_CAP).unwrap();
            (0..cap).for_each(|token| {
                feed(&mut book, token, ProgressKind::Begin);
            });

            let extra = feed(&mut book, cap, ProgressKind::Begin);
            let again = feed(&mut book, 0, ProgressKind::Begin);

            assert_eq!(
                extra,
                Observed::Begun {
                    was_empty: false,
                    stored: false
                }
            );
            assert_eq!(
                again,
                Observed::Begun {
                    was_empty: false,
                    stored: true
                }
            );
            assert!(book.is_full());
            assert!(!book.open_tokens().contains(&int(cap)));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn parity_below_the_cap_without_stale_tokens_both_books_agree() {
        let mut every = LoadBook::new(Eviction::EveryFrame);
        let mut at_cap = LoadBook::new(Eviction::AtCap);
        let frames = [
            (1, ProgressKind::Begin),
            (2, ProgressKind::Begin),
            (1, ProgressKind::End),
            (3, ProgressKind::Begin),
            (3, ProgressKind::End),
            (4, ProgressKind::End),
            (2, ProgressKind::Begin),
        ];
        for (token, kind) in frames {
            tokio::time::advance(Duration::from_secs(1)).await;
            feed(&mut every, token, kind);
            feed(&mut at_cap, token, kind);
            assert_eq!(every.open_tokens(), at_cap.open_tokens());
        }
        for reading in [ServerStatusReading::Loading, ServerStatusReading::Ready] {
            every.observe_status(reading, Instant::now());
            at_cap.observe_status(reading, Instant::now());
            assert_eq!(every.reported_ready(), at_cap.reported_ready());
            assert_eq!(every.has_status(), at_cap.has_status());
        }
        assert_eq!(every.open_tokens(), at_cap.open_tokens());
    }

    #[tokio::test(start_paused = true)]
    async fn every_frame_ages_by_begin_and_at_cap_by_refresh() {
        let mut every = LoadBook::new(Eviction::EveryFrame);
        let mut at_cap = LoadBook::new(Eviction::AtCap);
        feed(&mut every, 1, ProgressKind::Begin);
        feed(&mut at_cap, 1, ProgressKind::Begin);
        for _ in 0..3 {
            tokio::time::advance(INDEXING_STALENESS_BOUND / 2).await;
            feed(&mut every, 1, ProgressKind::Report);
            feed(&mut at_cap, 1, ProgressKind::Report);
        }

        feed(&mut every, 2, ProgressKind::End);
        feed(&mut at_cap, 2, ProgressKind::End);

        assert!(every.is_empty(), "the lost end is dropped on any frame");
        assert!(
            at_cap.open_tokens().contains(&int(1)),
            "a reporting token stays"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_status_reading_outranks_the_tokens() {
        let mut book = LoadBook::new(Eviction::AtCap);
        feed(&mut book, 1, ProgressKind::Begin);
        assert!(book.stale_at(TokenAge::Began).is_some());

        assert!(!book.observe_status(ServerStatusReading::Ready, Instant::now()));

        assert!(book.stale_at(TokenAge::Began).is_none());
        assert!(book.observe_status(ServerStatusReading::Loading, Instant::now()));
        assert!(!book.observe_status(ServerStatusReading::Loading, Instant::now()));
        assert!(book.stale_at(TokenAge::Began).is_some());
    }
}
