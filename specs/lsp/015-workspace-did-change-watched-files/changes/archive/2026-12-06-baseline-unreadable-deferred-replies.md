---
tags:
  - sdd
  - delta
  - file-watching
created: 2026-12-06
status: merged
related:
  - "[[lsp/015-workspace-did-change-watched-files/spec]]"
---

# Delta: pre-spawn baseline, unreadable directories and deferred replies (#1049, #1073, #1074, #1078, #1088, #1089, #1092, #1093)

> [!info] References
> **Spec**: [[lsp/015-workspace-did-change-watched-files/spec]]

## ADDED

FR-035 (pre-spawn baseline, #1049) and FR-036 (unreadable directories, #1088) with their rule lists. Edge case rows for a permanently unreadable directory, a reopened one and a full registration queue.

## MODIFIED

### FR-027

Old: a root is partial only when some directory has no watch (capped listing, watch cap, system limit, failed recursive watch or watcher).

New: also on a refused watch, the watch-and-list round or directory bound, and an unreadable directory or entry; a newly watched directory is listed again (#1092, #1093).

### NFR-012

Old: the snapshot is installed before a register or unregister request is answered; relative bases are found by looking up the ancestors of the changed path.

New: compilation is off the message loop, the reply is deferred until the install, at most 256 replies and 8 MiB are queued (`-32603` past that), and bases are found in one pass over the path components (#1089).

### FR-017, FR-029, FR-032

Bounded stop of the enumeration (#1078); 64 KiB of glob text per connection stated; suspected deletions survive a stop (#1073, #1074).

### Known-bounds row #1073

Old: a delivery that fails while watching stops is not redone; its span is not owed.

New: a delivery that fails only after watching has stopped is not retried until the next loss.

## Deviations

- A refused directory watch is found by asking for the directories of a failed batch one by one, instead of the source returning the refused paths.
- Unreadable-directory handling was added during review: remembered directories no longer hold back the root, and the stored time is the earliest from which changes are unaccounted for.
