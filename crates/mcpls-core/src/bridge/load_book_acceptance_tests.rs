//! #1081: what `load_book.rs` and `indexing_lost_end_tests.rs` do not pin: a
//! property check of the parity claim, and the eviction cadence at the cap.
//! The lead (or developer-e) adds `#[cfg(test)] mod load_book_acceptance_tests;`
//! to `bridge/mod.rs`.

use lsp_types::ProgressToken;
use proptest::prelude::*;
use tokio::time::Instant;

use super::{Eviction, INDEXING_STALENESS_BOUND, LoadBook, TokenAge};
use crate::lsp::types::{PROGRESS_OPEN_CAP, ProgressKind, ServerStatusReading};

/// One frame of a connection: progress of one of a few tokens, or a status.
#[derive(Debug, Clone)]
enum Frame {
    Progress(i32, ProgressKind),
    Status(ServerStatusReading),
}

fn frames() -> impl Strategy<Value = Vec<Frame>> {
    let progress = (
        0..8_i32,
        prop_oneof![
            Just(ProgressKind::Begin),
            Just(ProgressKind::Report),
            Just(ProgressKind::End)
        ],
    )
        .prop_map(|(token, kind)| Frame::Progress(token, kind));
    let status = prop_oneof![
        Just(ServerStatusReading::Loading),
        Just(ServerStatusReading::Ready)
    ]
    .prop_map(Frame::Status);
    prop::collection::vec(prop_oneof![3 => progress, 1 => status], 0..64)
}

fn apply(book: &mut LoadBook, frame: &Frame) {
    match frame {
        Frame::Progress(token, kind) => {
            book.observe_progress(&ProgressToken::Int(*token), *kind, Instant::now());
        }
        Frame::Status(reading) => {
            book.observe_status(*reading, Instant::now());
        }
    }
}

proptest! {
    /// Eight tokens stay below the cap and no time passes, so no token is
    /// stale: both cadences must hold the same open tokens and read the same
    /// status.
    #[test]
    fn eviction_modes_agree_below_the_cap_without_stale_tokens(frames in frames()) {
        prop_assert!(8 < PROGRESS_OPEN_CAP);
        let mut every = LoadBook::new(Eviction::EveryFrame);
        let mut at_cap = LoadBook::new(Eviction::AtCap);

        for frame in &frames {
            apply(&mut every, frame);
            apply(&mut at_cap, frame);
            prop_assert_eq!(every.open_tokens(), at_cap.open_tokens());
            prop_assert_eq!(every.has_status(), at_cap.has_status());
            prop_assert_eq!(every.reported_ready(), at_cap.reported_ready());
            prop_assert_eq!(every.is_empty(), at_cap.is_empty());
        }
    }
}

fn fill_to_the_cap(book: &mut LoadBook) {
    let cap = i32::try_from(PROGRESS_OPEN_CAP).unwrap();
    for token in 0..cap {
        book.observe_progress(
            &ProgressToken::Int(token),
            ProgressKind::Begin,
            Instant::now(),
        );
    }
}

/// At the cap, `AtCap` drops the tokens that stopped reporting and keeps the
/// one that kept reporting; `EveryFrame` judges by `begin`, so the reporting
/// token is gone too.
#[tokio::test(start_paused = true)]
async fn begin_at_the_cap_evicts_by_refresh_for_at_cap_and_by_begin_for_every_frame() {
    let cap = i32::try_from(PROGRESS_OPEN_CAP).unwrap();
    let mut every = LoadBook::new(Eviction::EveryFrame);
    let mut at_cap = LoadBook::new(Eviction::AtCap);
    fill_to_the_cap(&mut every);
    fill_to_the_cap(&mut at_cap);
    tokio::time::advance(INDEXING_STALENESS_BOUND / 2).await;
    for book in [&mut every, &mut at_cap] {
        book.observe_progress(&ProgressToken::Int(0), ProgressKind::Report, Instant::now());
    }
    tokio::time::advance(INDEXING_STALENESS_BOUND / 2 + std::time::Duration::from_secs(1)).await;

    for book in [&mut every, &mut at_cap] {
        book.observe_progress(
            &ProgressToken::Int(cap),
            ProgressKind::Begin,
            Instant::now(),
        );
    }

    let expected_at_cap = [ProgressToken::Int(0), ProgressToken::Int(cap)];
    assert_eq!(at_cap.open_tokens(), expected_at_cap.into_iter().collect());
    assert_eq!(
        every.open_tokens(),
        std::collections::HashSet::from([ProgressToken::Int(cap)])
    );
}

/// `AtCap` never evicts below the cap: stale tokens stay open until a `begin`
/// finds the table full, whatever frames arrive meanwhile.
#[tokio::test(start_paused = true)]
async fn at_cap_keeps_stale_tokens_below_the_cap_on_any_frame() {
    let mut book = LoadBook::new(Eviction::AtCap);
    book.observe_progress(&ProgressToken::Int(1), ProgressKind::Begin, Instant::now());
    tokio::time::advance(INDEXING_STALENESS_BOUND * 2).await;

    book.observe_progress(&ProgressToken::Int(2), ProgressKind::Begin, Instant::now());
    book.observe_progress(&ProgressToken::Int(2), ProgressKind::End, Instant::now());

    assert!(book.open_tokens().contains(&ProgressToken::Int(1)));
    assert!(book.latest_live_token(TokenAge::Refreshed).is_none());
}
