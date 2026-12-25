---
aliases:
  - workspace/didChangeWatchedFiles
  - Watched file change notifications
  - Client-side file watching
tags:
  - sdd
  - spec
  - enhancement
  - lsp-bridge
  - file-watching
  - competitor-gap
created: 2026-11-06
status: implemented
related:
  - "[[constitution]]"
  - "[[lsp/001-lsp-server-lifecycle-and-respawn/spec|lsp/001-lsp-server-lifecycle-and-respawn]]"
  - "[[lsp/010-workspace-configuration-push/spec|lsp/010-workspace-configuration-push]]"
  - "[[mcp/008-manual-lsp-server-restart/spec|mcp/008-manual-lsp-server-restart]]"
  - "[[mcp/014-tools-list-payload-size/spec|mcp/014-tools-list-payload-size]]"
  - "[[bridge/002-document-tracker-synchronization/spec|bridge/002-document-tracker-synchronization]]"
  - "[[bridge/010-workspace-containment-single-predicate/spec|bridge/010-workspace-containment-single-predicate]]"
  - "[[runtime/003-workspace-supplied-code-execution/spec|runtime/003-workspace-supplied-code-execution]]"
  - "[[lsp/017-on-demand-server-start-and-idle-stop/spec|lsp/017-on-demand-server-start-and-idle-stop]]"
---

# Feature: Report on-disk file changes to language servers with `workspace/didChangeWatchedFiles`

> [!info] Metadata
> **Type**: enhancement (competitor gap)
> **Priority**: P3
> **Author**: Andrei G.
> **Source**: continuous-improvement competitor gap analysis
> **Issue**: #889; #1051; #1049, #1073, #1074, #1078, #1088, #1089, #1092, #1093; #1143, #1098, #1069

> [!abstract]
> mcpls re-syncs a document it has open when its `(mtime, size)` changes, but it never tells a
> language server about files created, deleted or changed on disk that mcpls has not opened:
> no `workspace/didChangeWatchedFiles` is ever sent, and the client capabilities disable dynamic
> registration, so servers are told they may not register file watchers. A server that relies on
> its client for file watching then serves stale cross-file results (new files invisible, deleted
> files still present, manifest changes unapplied) until it is restarted with `restart_server`.
> This spec requires that mcpls can report on-disk changes to the servers that asked for them,
> bounded in memory and event rate, contained to the workspace, per-server routed, and disabled
> in untrusted-workspace mode. Decided (Section 9) and implemented: an automatic,
> registration-gated watcher on native file events, with no MCP tool.

> [!success] Implementation status (2026-11-30)
> Implemented for #889. Verified on macOS, including live runs against real servers (SC-001).
> The Linux (per-directory) performance criterion (SC-010) was verified in a Linux VM; the
> Windows backend was not run live. Unit tests of the feature pass in CI on Linux, macOS and
> Windows; the process-level acceptance tests are Unix only. Section 1 describes the state before
> the change.

## 1. Overview

### Problem Statement

`crates/mcpls-core/src/bridge/state.rs` sends `textDocument/didOpen` lazily on the first access
to a file and, for a document it already holds open, compares `(mtime, size)` on the next access
and sends `textDocument/didChange` when they differ (with the mtime-settled rule of
[[bridge/002-document-tracker-synchronization/spec|bridge/002]]). That covers only documents mcpls
itself opened.

`workspace/didChangeWatchedFiles` appears nowhere in `crates/mcpls-core/src`. The client
capabilities built in `crates/mcpls-core/src/lsp/lifecycle.rs` set `workspace` to
`workspace_folders: Some(true)` and an optional `configuration`, and every `dynamic_registration`
is `Some(false)`. A server therefore sees a client that does not support
`workspace/didChangeWatchedFiles` registration, and mcpls answers an unsolicited
`client/registerCapability` with a null result and ignores its content
(`crates/mcpls-core/src/lsp/client.rs`, `server_request_result`).

The files an AI client changes through its own editing tools are exactly the files mcpls never
opens: new source files, deleted files, and build inputs such as `compile_commands.json`,
`tsconfig.json`, `go.mod` and `Cargo.toml`. For servers that depend on the client for file
watching, those changes are invisible. Other servers fall back to their own watchers and are
unaffected. Which servers fall in which group is recorded in SC-001 (Section 7).

The only current remedy is `restart_server`
([[mcp/008-manual-lsp-server-restart/spec|mcp/008]]), which discards the whole server state and
re-indexes. That spec left "notifying a server of a changed manifest without restarting it
(`workspace/didChangeWatchedFiles`, `workspace/didChangeConfiguration`)" out of scope as tracked
separately if wanted. `workspace/didChangeConfiguration` has since shipped
([[lsp/010-workspace-configuration-push/spec|lsp/010]]); the file-watching half has not.

Other LSP-to-MCP bridges forward file-change notifications, in at least one case through both an
explicit tool and an automatic debounced watcher of the workspace root. This is a parity gap, not
a conformance failure: dynamic registration is optional in the protocol.

> [!warning] Server-side staleness is not demonstrated
> A live reproduction against clangd (a `compile_commands.json` change, with and without a
> notification) was attempted, but clangd's background index did not answer `workspace/symbol`
> within the test window in either arm. The gap itself (no capability, no notification) is
> established from code; the user-visible impact per server was measured later (SC-001): pyright,
> gopls and the native TypeScript server do not see on-disk changes without the notification.

### Goal

When files change on disk outside mcpls, every connected server that asked to be told about such
changes receives a correct, bounded, workspace-contained `workspace/didChangeWatchedFiles`
notification, so its cross-file results do not stay stale until a restart.

### Out of Scope

- Replacing or changing the `(mtime, size)` re-sync of open documents
  ([[bridge/002-document-tracker-synchronization/spec|bridge/002]]).
- `workspace/willRenameFiles`, `workspace/didRenameFiles`, `workspace/didCreateFiles`,
  `workspace/didDeleteFiles` (file-operation notifications): a different capability negotiated by
  the server, tracked separately if wanted.
- Applying edits to disk: mcpls does not write files; this feature only reports changes made by
  others.
- Changing server configuration on a manifest change (`workspace/didChangeConfiguration` is
  settled in [[lsp/010-workspace-configuration-push/spec|lsp/010]]).
- Watching paths outside the workspace roots, including symlink targets that escape them.
- Automatic restart of a server when a notification is not honored; `restart_server` remains the
  fallback.
- An explicit watched-files MCP tool (Section 9).
- Reading `.gitignore`, kqueue platforms, periodic sweeps of a fully watched root on Linux and
  Windows (macOS has one, FR-024), and detection of deletions of files mcpls never reported.

## 2. User Stories

### US-001: A new file becomes visible without a restart

AS AN AI coding agent that created a source file with an editing tool
I WANT the language server to learn about the new file
SO THAT `workspace_symbol_search`, `get_references` and diagnostics include it without a restart.

**Acceptance criteria:**
```
GIVEN a running server that registered a watcher matching **/*.ext
  AND an indexed workspace
WHEN a new matching file is created on disk by a process other than mcpls
THEN the server receives workspace/didChangeWatchedFiles with one Created change for that file
  AND a following cross-file query that depends on the file reflects it
```

### US-002: A deleted file stops appearing in results

AS AN AI coding agent that deleted a file
I WANT the server to drop it
SO THAT references and symbols do not point at a file that no longer exists.

**Acceptance criteria:**
```
GIVEN a server that registered a watcher matching the file
WHEN the file is deleted on disk
THEN the server receives one Deleted change for it
  AND a document mcpls holds open for it is closed with textDocument/didClose
```

### US-003: A manifest change is applied without restarting the server

AS AN AI coding agent that edited `Cargo.toml`, `go.mod`, `tsconfig.json` or `compile_commands.json`
I WANT the server to be told the build input changed
SO THAT it reloads the project model without losing its whole index.

**Acceptance criteria:**
```
GIVEN a server that registered a watcher matching the manifest
WHEN the manifest is modified on disk
THEN the server receives one Changed change for it, after the write has settled
```

### US-004: A server that does not want notifications receives none

AS AN operator
I WANT only servers that registered file watchers to be notified, and only about matching files
SO THAT servers with their own watchers, and unrelated servers in a multi-server workspace, are not
flooded or confused.

**Acceptance criteria:**
```
GIVEN two servers, one that registered a watcher for **/*.py and one that registered none
WHEN a .py file changes on disk
THEN only the first server receives a notification, and only for files its registration matches
```

### US-005: An untrusted workspace cannot use file watching to widen its reach

AS A user running mcpls with `--workspace-trust untrusted`
I WANT file-change reporting to stay inside the boundaries of that mode
SO THAT a hostile workspace gains no new way to influence a server or the host.

**Acceptance criteria:**
```
GIVEN mcpls started with --workspace-trust untrusted
WHEN files change on disk, including through a symlink that points outside the workspace
THEN no change outside the workspace roots is ever reported
  AND the behavior of the feature in this mode is the one decided in Section 9
```

### US-006: An event storm does not exhaust memory or flood a server

AS AN operator of a long session
I WANT a bulk change (a branch switch, a package install, a build writing thousands of files) to be
coalesced and bounded
SO THAT mcpls memory stays flat and the server receives a few bounded notifications.

**Acceptance criteria:**
```
GIVEN a burst of file-system events far larger than the configured bounds
WHEN the burst is processed
THEN memory held for pending events never exceeds the bound
  AND the server receives deduplicated notifications, each within the per-notification bound
  AND the loss of precision, if any, is recorded rather than silent
```

## 3. Functional Requirements

| ID | Requirement | Priority |
|----|-------------|----------|
| FR-001 | THE SYSTEM SHALL be able to send `workspace/didChangeWatchedFiles` to a server, carrying changes of a closed typed kind (created, changed, deleted) that is serialized to the LSP numeric value only at the protocol boundary | must |
| FR-002 | WHEN a server has not registered a `workspace/didChangeWatchedFiles` watcher THE SYSTEM SHALL NOT send it that notification | must |
| FR-003 | WHEN a server registers or unregisters watchers through `client/registerCapability` and `client/unregisterCapability` THE SYSTEM SHALL record the registration per server and SHALL answer the request as the protocol requires | must |
| FR-004 | THE SYSTEM SHALL advertise `workspace.didChangeWatchedFiles` with `dynamicRegistration` only when the feature is able to honor registrations for that server | must |
| FR-005 | WHEN a change matches a server's registered glob pattern and watch kind THE SYSTEM SHALL include it in that server's notification, and SHALL NOT include a change that matches no registration of that server | must |
| FR-006 | THE SYSTEM SHALL support both plain string glob patterns and relative patterns (base URI plus pattern) of LSP 3.17 in registrations | must |
| FR-007 | THE SYSTEM SHALL report only paths inside the canonical workspace roots (deduplicated to the outermost), checked lexically on events and without following or reporting symlinks | must |
| FR-008 | WHEN several changes for one file arrive within the settle window THE SYSTEM SHALL coalesce them into one change using documented rules (create then delete cancels, delete then create is changed, repeated changes are one) | must |
| FR-009 | THE SYSTEM SHALL bound pending events, events per notification and path length (FR-030). Events dropped because a queue or the pending set is full SHALL be recorded and recovered by a sweep. A path over the length bound is ignored without a record | must |
| FR-010 | WHEN pending events exceed the bound or the backend reports lost events THE SYSTEM SHALL drop the pending events and sweep the affected roots (FR-024); the protocol has no rescan event | must |
| FR-011 | THE SYSTEM SHALL route each notification only to the servers whose registration matched, and a failure to deliver to one server SHALL NOT affect another | must |
| FR-012 | WHEN a server is restarted or respawned THE SYSTEM SHALL drop its recorded registrations and pending events, and SHALL send nothing to the replacement until it registers again | must |
| FR-013 | WHEN a deleted file is a document mcpls holds open THE SYSTEM SHALL close it in the document tracker before the event is sent, and WHEN a changed file is open THE SYSTEM SHALL re-sync it with `didChange` (no `didSave`) before the event is sent | must |
| FR-014 | WHEN `--workspace-trust untrusted` is active THE SYSTEM SHALL keep the feature fully off (no capability, no registry, no watcher), and no environment variable or config key SHALL enable or relax it | must |
| FR-015 | THE feature SHALL work on Linux, macOS and Windows, including case-insensitive file systems, and SHALL NOT depend on event ordering or timing guarantees that differ between platform watcher backends | must |
| FR-016 | Not applicable: the decided shape has no explicit tool | may |
| FR-017 | THE SYSTEM SHALL watch only workspace roots, apply the skip rules of FR-023, and stop the watcher, sweeps and delivery tasks on shutdown without leaking threads or handles. A stop SHALL end the directory enumeration and wait for it at most 2 s before any new one can start; a walk stuck in a system call is detached and sends nothing more (#1078) | should |
| FR-018 | THE log output for dropped, coalesced or rejected events SHALL be rate limited and SHALL NOT include server-controlled or file-content data | must |
| FR-019 | Not done: no tool reports whether file watching is active; truncated registrations and partial coverage are logged at WARN (Section 9) | may |
| FR-020 | Regression and integration tests SHALL cover registration, matching, coalescing, bounds, containment, respawn and the untrusted-mode behavior, using a fake server that registers watchers | must |
| FR-021 | THE testing playbooks under `.local/testing/` SHALL gain a file-watching case and the coverage status for the lifecycle subsystem SHALL be reset | must |

### Decided mechanics

| ID | Requirement | Priority |
|----|------------|----------|
| FR-022 | THE capability SHALL be resolved per server per spawn: disabled in an untrusted workspace or on a platform other than Linux, macOS or Windows; otherwise the `client_file_watching` key (`enabled` or `disabled`) when set; otherwise disabled for the command stem `rust-analyzer` (which watches for itself) and enabled for every other server. Enabled advertises `dynamicRegistration` and `relativePatternSupport`. A wrapped launch does not match the stem. Without a watcher listening (as under `mcpls doctor`) nothing is advertised | must |
| FR-023 | THE roots SHALL be watched only while some running connection has a non-empty registry, without following symlinks. `.git`, `.hg`, `.svn`, `.jj`, `target` and `__pycache__` are never entered or reported; direct entries of `node_modules` are reported and nothing deeper; `.gitignore` is not read. Linux watches directory by directory (batches of 1,024, at most 65,536 per process); macOS and Windows use one recursive watch per root | must |
| FR-024 | THE SYSTEM SHALL sweep (walk and compare modification times, at most 100,000 entries) only on a trigger: lost events (`Rescan`), a failed or refused delivery or a registration lapse (`Lost`), the first registration of a connection, once, 1 s after it, and again for a root when its Linux directory enumeration finishes (`Registered`), a partially watched root every 120 s (`Partial`), on macOS a fully watched root every 300 s (`Backstop`, #1143), and a directory whose listing was cut (`Cut`). `Registered` and `Cut` sweeps are exempt from the spacing that otherwise separates sweeps of one root by at least 10 s and 20 times the last sweep duration. Rules for `Backstop` below. Linux and Windows do not sweep a fully watched root periodically | must |
| FR-025 | AFTER a `Rescan`, `Lost`, `Partial` or `Backstop` sweep THE SYSTEM SHALL report as deleted every known path under the swept directory that is gone, closing its tracked document. Known paths are a bounded set of 10,000 reported files. A failed sweep delivery is made up for from that sweep's own starting point, and a failed `Cut` delivery lists that directory again | must |
| FR-026 | WHEN a directory appears (created or moved in) THE SYSTEM SHALL list it, at most 10,000 files and 10,000 directories, and report the files as created. A cut listing gets one `Cut` sweep of that directory, which also reports files with old modification times and recovers no deletions | must |
| FR-027 | A root SHALL be partial only when part of it may go unreported: on Linux a directory-capped listing, the watch cap, the system watch limit, a directory whose watch was refused (it is asked for again), or new directories still appearing after 64 watch-and-list rounds or `MAX_SCANNED_DIRS` (10,000); on any platform a directory or entry that cannot be read (FR-036), a recursive watch that could not be installed, or a watcher that failed to start. A recursive backend never becomes partial from a cut listing. A newly watched directory SHALL be listed again after its watch is installed, so a file created between the first listing and the watch is reported (#1092, #1093) | must |
| FR-028 | BEFORE a routed request to a server with at least one registered watcher THE SYSTEM SHALL send it the pending changes, waiting at most 250 ms and never for another server. Pending means delivered by the operating system: the ordering does not cover an event that has not arrived yet (see Documented residuals) | must |
| FR-029 | PER connection: 64 registrations, 512 watchers, 1,024 B per glob, 64 KiB of glob text, 256 B per registration id. An over-bound registration is truncated and answered normally, and undecodable parameters are answered `-32602`. A relative pattern whose base is outside the workspace roots never matches, and a glob that does not compile is skipped. Per request at most 1,024 watchers are parsed; past it the registration is truncated. A registration whose globs do not compile together is matched watcher by watcher. Globs use literal separators and are case-insensitive on macOS and Windows | must |
| FR-030 | Event bounds: 8,192 queued events and 20,000 pending paths (past either, rescan), 4,096 B per path, 1,000 events per notification, flush after 100 ms of quiet or 1 s of age, 8 queued batches per connection (past it the delivery counts as lost) | must |
| FR-031 | THE SYSTEM SHALL keep an internal `Placed` change kind for a file that appeared by rename into place, was not removed first and is not known. WHEN a notification is built for a connection, `Placed` SHALL become created if the watcher wants created, else changed if it wants changed, else nothing. A watcher without the create kind therefore still hears the first atomic save of a never-reported file (#1058) | must |
| FR-032 | WHEN a connection registers (the `Registered` trigger) THE SYSTEM SHALL record per connection and root whether the first walk finished (`First`) or was covered (`Covered`). A walk that finishes `Complete` or `Truncated` makes the root `Covered`. A stop never loses the span of a queued or running `Registered` or `Lost` sweep: a stopped `First` walk is run again; the span of a stopped `Covered` walk, lapse sweep or loss redo is owed to the next catch-up or lapse sweep, which starts at or before it. A later catch-up or lapse sweep starts from the end of the previous coverage minus the slack, not from the session start. Entries of connections that are no longer live are dropped at reconcile (#1055). A stop also keeps the suspected deletions of a queued or unfinished recovery sweep, to be told to that connection once it registers again (#1073, #1074) | must |
| FR-033 | THE `Registered` sweeps of several connections for one root SHALL share one walk. Each connection receives only modifications at or after its own start point, with kinds computed against that start point. A sweep clears a connection's `Lost` delivery state only when it was `Complete`, the connection was in its audience and the connection's start point is not later than the loss. A registration made during a running walk costs a second walk (#1053) | must |
| FR-034 | WHEN a connection's watchers lapse and another connection keeps the root watched THE SYSTEM SHALL remember, per connection, the paths deleted while it was lapsed (what the shared record of known files no longer holds once reported), up to `MAX_SCANNED_FILES` (10,000), so a later `Lost` sweep reports their deletions. Past the cap the rest is not remembered and one `debug!` is logged. A `Cut` sweep skips a path whose modification time equals the one recorded when the listing was reported, up to 10,000 recorded paths per plan, past which a file can be reported twice (#1054, #1056) | must |
| FR-035 | BEFORE a server is spawned (every start, respawn and restart) THE SYSTEM SHALL record a baseline of the recently modified workspace files, and WHILE the connection holds it a sweep SHALL skip a file only when its device, inode, size, modification time and change time all equal the recorded ones. A missing entry or any difference sends the file as before, and the 2 s registration tolerance is unchanged (#1049). Rules below | should |
| FR-036 | WHEN a sweep cannot read a directory THE SYSTEM SHALL remember it per root with the time from which its changes are unaccounted for, SHALL keep the root partial while any is remembered, and WHEN it becomes readable again SHALL sweep that subtree for every registered connection from that time minus the 1 s slack (#1088). Rules below | must |

#### Pre-spawn baseline (FR-035)

- Unix only (other platforms expose no change time). Not recorded when file watching is off for the server (including untrusted mode) or no watcher is listening, when the previous connection of the same server id never registered a watcher, or after an earlier probe of that server exceeded its bounds or deadline.
- The probe follows the skip rules of FR-023 and records only files modified since 2 s before the walk began whose modification and change times both have a non-zero sub-second part.
- Bounds: 100,000 visited entries, 32 MiB of path bytes and 1 s of walking; the spawn waits at most 1.5 s. Past any of them there is no baseline.
- When something was recorded, the spawn waits a further 50 ms. Assumption: where the sub-second part is non-zero, change-time granularity is at most 50 ms, so a write in the same tick as its fingerprint precedes the spawn and the server reads it.
- The baseline is dropped once the connection's first sweeps of every root have finished, including the catch-up sweeps of a Linux directory enumeration, or 60 s after spawn, whichever comes first.

#### Periodic sweep of a fully watched root (FR-024, #1143)

`FSEvents` can lose a change without a callback and without a rescan flag, so on macOS nothing else would report it.

- A `Backstop` sweep looks back to the start of the previous one minus 1 s (the first to the start of the watch), skips files already reported, recovers deletions of known files and tells every connection. It is bounded by the 100,000 entries and the spacing of FR-024, so it takes at most about 5% of the time.
- A `Backstop` or `Partial` sweep that fails or panics is queued again one period later, from the same start. Any other sweep that fails is queued again after the spacing of FR-024 with all it owed; one that failed after watching stopped owes it as a stopped sweep does (#1157).
- A partial root has no `Backstop` sweep: its `Partial` sweep replaces it and takes over its look-back.
- A stop owes the look-back of a queued or running `Backstop` sweep to every `Covered` connection, which its next lapse sweep honors (FR-032).
- A sweep that finds something is logged at `info!` with the counts only.

#### Unreadable directories (FR-036)

- Only an access or other I/O error counts as unreadable; a directory that is missing or no longer a directory has vanished and does not affect coverage.
- The recorded time is where the finding sweep looked back to; for a `Cut` sweep, which looks back to the epoch, it is the root's partial watermark, else the sweep's start. Every later sweep that finds the directory unreadable again lowers the stored time to the earlier of the stored value and its own.
- A sweep whose only gaps are already remembered directories counts as `Complete`: it settles a `Lost` delivery, advances the partial watermark and makes the root `Covered`, so a permanently unreadable directory does not freeze the root.
- A sweep with a gap that is new or names no place is not `Complete`: it settles no loss, a `Partial` sweep keeps its starting point, and a `Registered` sweep leaves the connection `First` and the root partial.
- At most 1,024 directories are remembered per root; past that, every sweep with an unreadable directory counts as not `Complete` for that root.
- The record of unreadable directories survives a stop (#1098): the next run starts those roots partial, sweeping from the earliest recorded time. It ends with the watcher task. A stop between finding a directory readable again and sweeping it loses that directory's span.

## 4. Non-Functional Requirements

| ID | Category | Requirement |
|----|----------|-------------|
| NFR-001 | Type safety | Change kind, watch kind (a closed flag set, not a raw integer), registration, glob pattern, watched path and bounded counts are distinct types; raw `u8`, `i32` and `String` values appear only at the serde boundary, per [[constitution]] and the user type-safety rule |
| NFR-002 | Memory | Pending events, registrations per server, and glob patterns per registration have fixed upper bounds; memory for a burst is constant in burst size |
| NFR-003 | Event rate | Notifications are coalesced by the settle window and bounded per notification (FR-030); there is no separate per-interval rate limit |
| NFR-004 | Security | No path outside the workspace roots is reported; no symlink is followed out of a root; path and pattern lengths are bounded; server-supplied glob patterns cannot cause unbounded matching time |
| NFR-005 | Untrusted mode | In `--workspace-trust untrusted` the feature is fully off |
| NFR-006 | Portability | Tests do not rely on platform-specific event ordering or symlink availability on Windows, and fake executables use `.exe` on Windows. Engine tests use an injected clock where one exists. Tests that drive a real watcher or a real process (the native-watcher engine test and the process-level `lifecycle_acceptance` tests) may poll until a deadline for an observable condition, and may use one bounded wait where the absence of an event is asserted or the first-sweep settle is awaited; they do not use a fixed sleep as the only synchronisation, except a deliberate delay that simulates operating-system event latency (#1068). A deadline on an event of the real watcher allows for late delivery (3 min, #1141), and those tests run first and with no other test beside them (`.config/nextest.toml`), because `FSEvents` lost events while the test suite churned the file system; in CI they get one retry, so two attempts fit the job timeout (#1143). The process-level `lifecycle_acceptance` tests run on Linux, macOS and Windows; only the shell-wrapper test and the symlink part are Unix-only (#1069). The order of FR-028 is checked without a clock by an engine test; the process-level test keeps the tree busy, so that for 1 s (FR-030) only a flush sends the change, waits 500 ms for the event and passes if one of 5 attempts shows the order (#1134) |
| NFR-007 | Isolation | A slow or failed server does not block event processing for another server (graceful degradation, [[constitution]] Section I) |
| NFR-008 | Concurrency | No registry or tracker lock is held across an `await` on an LSP write |
| NFR-009 | Compatibility | Any new tool or capability field is recorded in `CHANGELOG.md` with its PR link; pre-1.0 compatibility is not a constraint |
| NFR-010 | Dependencies | A new dependency requires justification in `CHANGELOG.md` and the PR; the `fuzz/Cargo.lock` refresh rule applies |
| NFR-011 | Idle cost | With no registered watcher and no explicit call, the feature adds no thread, handle or per-event work |
| NFR-012 | Matching cost | Each registration is compiled once and reused until replaced, outside the lock that readers of the registry take, on the blocking pool and off the message loop, which keeps reading meanwhile. Changes are matched against an immutable snapshot. A register or unregister request is answered only after a snapshot containing its effect (or a later one) is installed and delivery is signalled; requests are applied in order, and among queued requests for one id the last wins. Per connection at most 256 replies are owed and 8 MiB of request data is queued; a request past either bound is answered `-32603` at once and changes nothing. A queued registration is first trimmed to the limits of FR-029 and reads as truncated. When the connection closes, nothing more is applied and owed replies are dropped. Relative bases are found in one pass over the components of the changed path, so the cost does not grow with the number of bases (#1051, #1089) |

## 5. Data Model

| Entity | Description | Key Attributes |
|--------|-------------|----------------|
| File change | One reported on-disk change | typed kind (created, changed, deleted), workspace-contained path (bounded URI) |
| Watch kind set | Which change kinds a watcher wants | closed flag set (create, change, delete), default all |
| Watcher registration | One server-registered file watcher | server, registration id, glob pattern (plain or relative), watch kind set |
| Registration table | Per-server set of registrations | owner, bounded count, cleared on respawn |
| Pending change set | Coalesced, bounded events awaiting the settle window | server, path to kind, bound, dropped marker |
| Dropped-events marker | Typed record that events were lost to a bound | server, set or clear, policy outcome (Section 9) |

## 6. Edge Cases and Error Handling

| Scenario | Expected Behavior |
|----------|-------------------|
| File created then deleted within the settle window | No notification (FR-008) |
| File deleted then re-created within the window | One changed (FR-008) |
| A file mcpls already reported gets a create event again | Changed; some backends keep the create flag |
| Created versus changed on macOS | The kinds may swap, since the backend coalesces event flags |
| Directory deleted or moved away | Deleted for the path and for every known file under it |
| Directory appears (created or moved in) | Listed and reported as created (FR-026), on every platform |
| Burst above the bounds | Pending events dropped, roots rescanned (FR-010) |
| Path outside the roots, or a symlink | Never reported (FR-007) |
| Pattern with a base outside the roots | Accepted, never matches |
| Over-long or excess registrations | Truncated, answered, one WARN per connection |
| `client/unregisterCapability` for an unknown id | Answered, no state change |
| Server removes its last watcher and registers again | A `Lost` sweep covers the lapse |
| Directory that stays unreadable | The root stays partial and is swept every 120 s; sweeps still settle losses and advance (FR-036) |
| Unreadable directory becomes readable | Its subtree is swept from the time its changes became unaccounted for (FR-036) |
| Too many pending registration requests | Answered `-32603`, no state change (NFR-012) |
| Server restarted, respawned or idle-stopped | Its registry dies with the connection (FR-012) |
| Watcher fails to start | Every root is partial and swept every 120 s; one WARN. Changes can be up to 120 s late and deletions are found only for known files |
| Linux watch limit or cap reached | The affected root is partial (FR-027), one WARN |
| Very large new directory | Counted before listing (at most 10,000 directories and `MAX_SWEPT_ENTRIES` entries); every subdirectory is watched before the listing, then the listing is reported once. A directory over either bound makes its root partial; a cut listing is swept once, skipping files already reported, and if that sweep is cut too one WARN says some files are not reported (FR-034) |
| Atomic save (rename into place) of a never-reported file | Delivered as created to a watcher that wants it, else as changed (FR-031) |
| Network file system | Remote changes raise no events (on Windows shares it depends on the file server); not detected; `restart_server` is the fallback |
| Untrusted workspace | Feature off (FR-014) |

### Documented residuals

- A deletion of a file mcpls never reported (not known, or evicted from the 10,000 known paths)
  that happens during an event loss is not reported. A very large recursive removal can be
  under-reported for the same reason.
- A write whose event the operating system has not delivered yet can be overtaken by a request,
  as can a write just after a root is first watched. A flush that takes longer than 250 ms also
  lets the request go first. Whether a server applies the notification before it answers is
  server-dependent.
- Neither the latency nor the delivery of an event is guaranteed. On a heavily loaded machine
  macOS `FSEvents` has delivered a rename 15 minutes late, and has delivered nothing for a write
  within 30 minutes, with no rescan flag (#1141). mcpls cannot detect such a loss: on macOS the
  `Backstop` sweep bounds it to one period plus spacing for a change that gives a file a new
  modification time, below the entry limit. It does not cover a file moved in with an old
  modification time, the deletion of a file never reported, or a tree above 100,000 entries;
  those stay unreported until a later event or sweep covers the file.
- A request does not wait for a sweep.

### Known bounds tracked as follow-ups

| Issue | Bound |
|-------|-------|
| Limits of FR-031 to FR-034 | A registration during a running walk costs a second walk; lapse deletions beyond 10,000 paths per connection are not reported; a directory over `MAX_SCANNED_DIRS` or `MAX_SWEPT_ENTRIES` leaves its root partially watched; a `Cut` plan records at most 10,000 reported paths (#1053 to #1056) |
| #1073 | A delivery that fails only after watching has stopped is not retried until the next loss |
| #1057 | A write right after watching starts can reach the server after the next request |

## 7. Success Criteria

| ID | Metric | Target |
|----|--------|--------|
| SC-001 | Per server, a created-file, deleted-file and manifest-change scenario with and without the notification | A table of per-server results (below) |
| SC-002 | Fake server that registers `**/*.fk` | Receives exactly one correctly typed notification per settled change and none for unmatched files |
| SC-003 | Fake server that registers nothing | Receives no notification in any scenario (FR-002) |
| SC-004 | Burst of N events, N far above the pending bound | Pending events within the bound; notifications each within the per-notification bound |
| SC-005 | Files and symlinks outside the workspace roots | Zero reported |
| SC-006 | Respawn and `restart_server` | Registrations and pending events cleared; none sent to the replacement before it registers |
| SC-007 | Untrusted mode | No capability and no watcher, whatever the key |
| SC-008 | CI on Linux, macOS and Windows | Feature tests pass; engine tests use the injected clock, while native-watcher and process-level tests synchronise by deadline polling, with a bounded wait only where absence is asserted (NFR-006) |
| SC-009 | Existing tools with no registered watcher | No watch and no request delay (NFR-011); this feature adds no tool |
| SC-010 | Linux directory enumeration and watch installation of about 50,000 directories, requests served meanwhile | At most 3 s |

### Open verification

- [ ] SC-008: process-level and native-watcher tests poll to a deadline and keep one bounded wait
  per absence check or first-sweep settle (#1068); met in the code of this change, but not
  confirmed until CI on Linux, macOS and Windows passes after it merges
- [x] SC-010: passed. 50,101 of 50,101 directories watched in 0.60, 1.28 and 1.23 s (three runs,
  from registration to the full inotify watch count, 0.1 s polling), with neither the 65,536 cap
  nor the system limits reached. Hover during enumeration was served at p50 1.4 to 7.1 ms, p95 100
  to 172 ms, max 209 ms, higher than after coverage (p50 about 0.5 ms, max 4.2 ms); the first call
  of each run, baseline included, was answered "still initializing". Environment: release build
  with a fake server registering `**/*`, in a Linux VM (Docker Desktop on a macOS host, arm64,
  12 CPUs, 8 GB, overlayfs), not a dedicated host, warm dentry cache; a cold cache was not measured

### SC-001 results

Raw LSP probe on macOS. The files were never opened with `didOpen` and results were observed
through `workspace/symbol`. Arms: A, no capability; B, capability advertised and changes notified
as registered; C, capability advertised, never notified.

| Server | A | B | C | Registrations seen in B |
|--------|---|---|---|-------------------------|
| rust-analyzer 1.102 nightly | sees all, own watcher (0.3 to 4.3 s) | sees all (0.4 to 2.1 s) | blind | same id registered three times; four relative patterns per package root, a plain manifest path and the user configuration directory; some bases outside the roots |
| pyright 1.1.408 | blind | 0.24 to 0.76 s | blind | `**`, then a new id with standard-library and site-packages bases; the old id unregistered |
| gopls 0.24.0 | blind | 0.24 to 0.31 s | blind | plain module and work files, plus relative Go source and module patterns |
| tsgo (TypeScript 7.0.2), one run | misses created files | 0.2 s | blind | plain absolute workspace globs, one lowercased, one under its own `node_modules` |
| typescript-language-server 5.1.3 | sees all (0.2 s) | same | same | none |
| clangd 21 (vendor build) | no positive observation | same | same | none |

Not measured: Linux and Windows backends, bursts, basedpyright, other clangd builds. Live runs of
the implementation on macOS passed for pyright, gopls, tsgo, rust-analyzer,
typescript-language-server and clangd.

## 8. Agent Boundaries

### Always (without asking)
- Reuse the single containment predicate, the bounded URI type, the existing rate-limited WARN mechanism and the injected clock used by the tracker.
- Reuse existing typed ids (`ServerId`) and routing for per-server delivery.
- Run the full pre-commit suite, refresh `fuzz/Cargo.lock` if `mcpls-core` dependencies change, and update `CHANGELOG.md` with the PR link.
- Update the `.local/testing/` playbooks and coverage status for any behavior change.

### Ask First
- Adding an explicit tool, or changing the watcher dependency.
- Changing the per-server capability default.
- Changing the sweep triggers or the untrusted-mode behavior.
- Any config key or CLI flag for this feature.

### Never
- Send a notification to a server that did not register a watcher.
- Report or watch a path outside the workspace roots, or follow a symlink out of one.
- Add an environment variable or config key that relaxes untrusted-mode behavior.
- Hold unbounded events, registrations or patterns, or let a server-supplied glob run unbounded.
- Log server-controlled or file-content data.
- Edit source files, manifests or CI files as part of writing this spec.

## 9. Resolved Questions

- **Product shape.** An automatic watcher on native file events (`notify` 9), no MCP tool and no
  periodic polling. `globset` compiles the watcher globs. The licence exceptions are one crate
  each: CC0-1.0 for `notify`, BSL-1.0 for `xxhash-rust`.
- **Registration.** Honored per server and gated on registration; a server that never registers
  receives nothing. The capability default and the `client_file_watching` key are in FR-022.
- **Bounds and truncation.** FR-029 and FR-030; an over-bound registration is truncated, never
  rejected.
- **Overflow and loss.** Trigger-only sweeps with deletion recovery through known paths
  (FR-024 to FR-027).
- **Open documents.** The tracker acts first, the event follows (FR-013).
- **Directory events.** FR-026 and the edge cases.
- **Ignore rules.** The fixed skip rules of FR-023; not configurable.
- **Untrusted mode.** Fully off, and no key relaxes it.
- **Platforms.** Linux, macOS and Windows.
- **Network file systems.** Documented, not detected and not reported in responses.
- **FR-019 surface.** None.
- **Priority.** Unchanged (P3) after SC-001.

## 10. See Also

- [[constitution]] — project principles
- [[MOC-specs]] — all specifications
- [[lsp/001-lsp-server-lifecycle-and-respawn/spec|lsp/001]] — message loop, lifecycle and respawn
- [[lsp/010-workspace-configuration-push/spec|lsp/010]] — the configuration half of workspace change notification
- [[mcp/008-manual-lsp-server-restart/spec|mcp/008]] — the current remedy and the deferred scope this spec picks up
- [[mcp/014-tools-list-payload-size/spec|mcp/014]] — `tools/list` size budget for a new tool
- [[bridge/002-document-tracker-synchronization/spec|bridge/002]] — open-document `(mtime, size)` re-sync and settle rule
- [[bridge/010-workspace-containment-single-predicate/spec|bridge/010]] — the containment predicate
- [[runtime/003-workspace-supplied-code-execution/spec|runtime/003]] — untrusted-workspace mode
- Code: `crates/mcpls-core/src/lsp/lifecycle.rs` (client capabilities), `crates/mcpls-core/src/lsp/client.rs` (`server_request_result`), `crates/mcpls-core/src/lsp/watched_files.rs` (registrations and matching), `crates/mcpls-core/src/lsp/watch_baseline.rs` (pre-spawn baseline), `crates/mcpls-core/src/bridge/state.rs`, `crates/mcpls-core/src/bridge/workspace_roots.rs`
- [LSP 3.17: workspace/didChangeWatchedFiles](https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#workspace_didChangeWatchedFiles)
