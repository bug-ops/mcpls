//! A lost `end` must neither pin the tracker at `Loading` nor block the latch.

use lsp_types::{ProgressParams, ProgressToken};

use super::indexing::{
    INDEXING_STALENESS_BOUND, IndexingState, IndexingTracker, PROGRESS_LATCH_IDLE, PROGRESS_SETTLE,
};
use crate::config::ServerId;

fn frame(kind: &str, token: i32) -> ProgressParams {
    ProgressParams {
        token: ProgressToken::Int(token),
        value: serde_json::json!({ "kind": kind }),
    }
}

#[tokio::test(start_paused = true)]
async fn a_lost_end_ages_out_on_the_next_frame_and_the_later_idle_begin_latches() {
    let mut tracker = IndexingTracker::new();
    let id = ServerId::from_static("lost-end");

    tracker.observe_progress(&id, &frame("begin", 1));
    assert_eq!(tracker.state(&id), IndexingState::Loading);

    tokio::time::advance(INDEXING_STALENESS_BOUND).await;
    assert_eq!(tracker.state(&id), IndexingState::Unknown);

    tracker.observe_progress(&id, &frame("begin", 2));
    tracker.observe_progress(&id, &frame("end", 2));
    assert_eq!(tracker.state(&id), IndexingState::Loading);

    tokio::time::advance(PROGRESS_SETTLE).await;
    assert_eq!(tracker.state(&id), IndexingState::Ready);

    tokio::time::advance(PROGRESS_LATCH_IDLE).await;
    tracker.observe_progress(&id, &frame("begin", 3));
    assert_eq!(tracker.state(&id), IndexingState::Ready);

    tracker.observe_progress(&id, &frame("begin", 4));
    tokio::time::advance(INDEXING_STALENESS_BOUND * 2).await;
    assert_eq!(tracker.state(&id), IndexingState::Ready);
}

#[tokio::test(start_paused = true)]
async fn a_frame_of_another_token_evicts_a_lost_end_by_its_begin_not_by_activity() {
    let mut tracker = IndexingTracker::new();
    let id = ServerId::from_static("lost-end-active");

    tracker.observe_progress(&id, &frame("begin", 1));
    for _ in 0..4 {
        tokio::time::advance(INDEXING_STALENESS_BOUND / 3).await;
        tracker.observe_progress(&id, &frame("begin", 2));
        tracker.observe_progress(&id, &frame("end", 2));
    }

    tracker.observe_progress(&id, &frame("begin", 3));
    tracker.observe_progress(&id, &frame("end", 3));
    tokio::time::advance(PROGRESS_SETTLE).await;

    assert_eq!(tracker.state(&id), IndexingState::Ready);
}
