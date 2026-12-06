//! #1084: overflow-safe deadline arithmetic. The lead adds
//! `#[cfg(test)] mod util_acceptance_tests;` to `lib.rs` once `deadline_after`
//! and `earlier_by` exist in `util.rs`.

use std::time::{Duration, SystemTime};

use tokio::time::Instant;

use crate::util::{deadline_after, earlier_by};

#[tokio::test(start_paused = true)]
async fn deadline_after_adds_a_representable_delay_exactly() {
    let now = Instant::now();

    assert_eq!(
        deadline_after(now, Duration::from_secs(90)),
        now + Duration::from_secs(90)
    );
}

/// A delay that overflows `Instant` pushes the deadline far out; it never
/// collapses to `now`, which would end the wait at once.
#[tokio::test(start_paused = true)]
async fn deadline_after_an_overflowing_delay_is_far_in_the_future() {
    let now = Instant::now();

    let deadline = deadline_after(now, Duration::MAX);

    assert!(deadline >= now + Duration::from_hours(24 * 365));
}

#[test]
fn earlier_by_subtracts_a_representable_span_exactly() {
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);

    assert_eq!(
        earlier_by(time, Duration::from_secs(40)),
        SystemTime::UNIX_EPOCH + Duration::from_secs(960)
    );
}

/// A span that cannot be subtracted looks back as far as possible; it never
/// falls back to `time` itself, which would look back not at all.
#[test]
fn earlier_by_an_overflowing_span_looks_back_as_far_as_possible() {
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);

    assert!(earlier_by(time, Duration::MAX) <= SystemTime::UNIX_EPOCH);
}
