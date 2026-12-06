---
aliases:
  - Watch coverage and sweeps delta
tags:
  - sdd
  - delta
  - lsp-bridge
  - file-watching
created: 2026-12-06
status: permanent
related:
  - "[[lsp/015-workspace-did-change-watched-files/spec]]"
---

# Delta: coverage, shared walks and lapse deletions (#1053, #1054, #1055, #1056, #1058, #1059, #1068)

> [!info] References
> **Spec**: [[lsp/015-workspace-did-change-watched-files/spec]]

## ADDED

FR-031 (`Placed` kind, #1058), FR-032 (per-root coverage and owed spans, #1055), FR-033 (shared `Registered` walk, per-connection start points, `Lost` reset rule, #1053), FR-034 (lapse deletions, `Cut` already-reported paths, #1054 and #1056). Edge case rows for a very large new directory and an atomic save of a never-reported file.

## MODIFIED

### NFR-006 and SC-008

Old: tests do not rely on wall-clock timing; feature tests pass without wall-clock sleeps beyond the injected clock.

New: engine tests use the injected clock; native-watcher and process-level tests poll to a deadline and keep one bounded wait where absence is asserted or the first-sweep settle is awaited (#1068). The open verification item for SC-008 stays open until CI confirms it after merge.

## REMOVED

Rows #1054, #1055, #1056 and #1058 of the known-bounds table (fixed); replaced by one row stating the remaining limits.

## Deviations

- `Audience::Each` and the registered start points use a `HashMap` keyed by connection, not a `BTreeMap`, since the connection id has no ordering.
- A `Cut` sweep never resets `Lost` delivery, and a `Truncated` sweep no longer does either.
- A stop records the owed span of queued and running `Registered` and `Lost` sweeps (lapse and loss redo) via `owe()` (review finding S1). Redelivery after a delivery that fails during the stop remains out of scope (#1073).
