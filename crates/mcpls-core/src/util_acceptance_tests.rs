//! #1084: the deadline helpers are exact for representable spans; their
//! overflow cases are tested in `util.rs`.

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

#[test]
fn earlier_by_subtracts_a_representable_span_exactly() {
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);

    assert_eq!(
        earlier_by(time, Duration::from_secs(40)),
        SystemTime::UNIX_EPOCH + Duration::from_mins(16)
    );
}
