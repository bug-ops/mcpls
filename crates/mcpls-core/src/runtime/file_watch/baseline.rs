//! The probe that records the recently modified files of the workspace just
//! before a language server is spawned, see [`crate::lsp::watch_baseline`].

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::time::{Instant, SystemTime};

use tracing::debug;

use super::aggregate::{Found, walk};
use super::sweep::MAX_SWEPT_ENTRIES;
use super::{REGISTERED_SLACK, outermost};
use crate::bridge::WorkspaceRoots;
use crate::lsp::watch_baseline::{BASELINE_BUDGET, WatchBaseline};
use crate::util::earlier_by;

/// Walks `roots` with the skip rules of the sweeps and records the fingerprint
/// of every file modified since [`REGISTERED_SLACK`] before the walk began, the
/// files a first sweep would report; blocks. `None` once the walk visits
/// [`MAX_SWEPT_ENTRIES`] entries or runs past [`BASELINE_BUDGET`], so a large
/// tree costs the spawn nothing.
pub fn probe(roots: &WorkspaceRoots) -> Option<WatchBaseline> {
    let begun = Instant::now();
    let from = earlier_by(SystemTime::now(), REGISTERED_SLACK);
    let mut entries = HashMap::new();
    let mut visited = 0_usize;
    for root in outermost(roots.canonical().to_vec()) {
        let mut over = false;
        walk(&root, &root, |found| {
            visited = visited.saturating_add(1);
            if visited > MAX_SWEPT_ENTRIES || begun.elapsed() > BASELINE_BUDGET {
                over = true;
                return ControlFlow::Break(());
            }
            if let Found::File {
                path,
                modified,
                fingerprint: Some(fingerprint),
                ..
            } = found
                && modified >= from
            {
                entries.insert(path, fingerprint);
            }
            ControlFlow::Continue(())
        });
        if over {
            debug!("the workspace is too large to record before the spawn");
            return None;
        }
    }
    Some(WatchBaseline::new(entries))
}
