---
aliases:
  - Diagnostics subscription staleness
  - One-shot lsp-diagnostics subscriptions
tags:
  - sdd
  - spec
  - enhancement
  - bridge
  - diagnostics
  - subscriptions
created: 2026-10-04
status: implemented
related:
  - "[[constitution]]"
  - "[[MOC-specs]]"
  - "[[mcp/002-mcp-resources-diagnostics/spec|mcp-resources-diagnostics]]"
  - "[[bridge/002-document-tracker-synchronization/spec|document-tracker-synchronization]]"
  - "[[bridge/004-get-diagnostics-flycheck-gap/spec|get-diagnostics-flycheck-gap]]"
---

# Feature: Notify `lsp-diagnostics://` Subscribers When a Pull Changes a Tracked File's Diagnostics

> [!info] Metadata
> **Author**: k05h31
> **Type**: enhancement
> **Priority**: P3
> **Related issues**: #574; feature under repair: #115 (resource subscriptions, [[mcp/002-mcp-resources-diagnostics/spec|mcp/002]]); follow-ups #648 (no-tool-call trigger, Option E shipped), #649 (notify on push-triggered eviction), #781 (`didSave` and cross-file refresh in the sweep)
> **Reproduced on**: release build, HEAD ad90190, stdio and HTTP (three sessions), rust-analyzer, tiny cargo project

## 1. Overview

### Problem Statement

`resources/subscribe` and `subscriptions/listen` on `lsp-diagnostics://<file>` fire only from one
source: a `textDocument/publishDiagnostics` push that the diagnostics pump
(`diagnostics_pump`, `crates/mcpls-core/src/lib.rs`) stores in `NotificationCache` and then offers
to each subscribed session. Nothing else in mcpls produces a notification. Three facts make that
source dry for a server such as rust-analyzer once the document has been published once:

1. **mcpls never tells the server a file was saved.** `textDocument/didSave` was never sent when
   this spec was written (shipped since #781 from the sweep, FR-009, FR-023, and since #1162 also from
   `get_workspace_diagnostics`). rust-analyzer runs its
   flycheck (`cargo check`) on `didSave`, and does not re-push a changed document's diagnostics
   after the first publishes.
2. **mcpls does not watch the disk.** The older `file_watcher` is gone. A tracked file is
   re-read only lazily, when a tool call reaches `DocumentTracker::ensure_open`
   (disk-staleness check, [[bridge/002-document-tracker-synchronization/spec|bridge/002]]), which
   sends `didChange`. With no tool call, the server is not told the file changed.
3. **A pull result is a dead end.** `Translator::handle_diagnostics`
   (`bridge/translator/diagnostics.rs`) merges the `textDocument/diagnostic` response with the
   cache, returns it to the caller, and drops it: it is not written to `NotificationCache` and
   not published to subscribers. rust-analyzer supports pull diagnostics, so after a resync the
   server answers the pull with the new error while pushing nothing.

Observed (issue reproduction): after the initial replay plus first publish (2
`notifications/resources/updated`), appending `fn zz() { let q: i32 = "s"; }` to `main.rs` and
calling `get_diagnostics` returns `E0308 expected i32, found &'static str`, so mcpls resynced the
file and rust-analyzer analysed it. Yet no `resources/updated` arrives within 4 s,
`get_cached_diagnostics` does not contain E0308, and reverting the file and pulling again also
notifies nobody. Over HTTP with sessions A and B on `main.rs` and C on `util.rs`: zero
notifications for any of them. The debug log shows only the two initial `publishDiagnostics`,
then `didChange` and `textDocument/diagnostic` with no further push.

Effect: for a pull-capable server the subscription feature is one-shot. A subscriber (an agent
waiting to learn whether its edit broke the build) is never told, and the two diagnostic read
paths disagree: `get_diagnostics` has the fresh error, `get_cached_diagnostics` and
`resources/read` do not. [[bridge/004-get-diagnostics-flycheck-gap/spec|bridge/004]] fixed the
opposite direction (push-sourced flycheck diagnostics missing from the pull); this spec is the
mirror gap (pull-sourced diagnostics missing from the cache and the subscription channel).

### Goal

A subscriber to `lsp-diagnostics://<file>` is told, without a notification storm, when a tool
call that pulled the file observed that the diagnostics a read of it returns have changed, for
servers that deliver diagnostics by pull as well as by push, and the cache and the pull path
report the same state.

> [!success] Decision
> Option A only (section 3): pull results are written to the cache and published. The trigger is
> a tool call that pulled (`get_diagnostics`); mcpls sends no `didSave`, watches no files and does
> not act on `workspace/diagnostic/refresh`. Option E (#648, FR-017..FR-021) adds a
> subscription-driven sweep that resyncs and re-pulls tracked, subscribed files every 2 s, so an
> on-disk edit that no tool call observes also notifies. #781 extends the sweep (FR-009, FR-022,
> FR-023): it sends `didSave` to servers that advertise it and re-pulls a subscribed file when
> another tracked file of its server changed. Since #1162 `get_workspace_diagnostics` sends
> `didSave` too (FR-023). Push behavior is unchanged (FR-007).

### Out of Scope

- Changing the push path for servers that already push after every change (pyright, gopls, etc.).
  Their behavior must not regress; they are the baseline for FR-007.
- Speculative or in-memory edits that never touch the disk
  ([[mcp/009-speculative-edit-diagnostic-preview/spec|mcp/009]]).
- Stateless-HTTP subscriptions (rejected by #482, [[mcp/003-mcp-2026-stateless-adoption/spec|mcp/003]]).
- Workspace-wide diagnostics (`workspace/diagnostic`) and subscriptions to files that are not
  tracked (`DocumentTracker`) by any session's activity.
- Retrying or extending the `ContentModified` handling ([[lsp/005-lsp-content-modified-retry/spec|lsp/005]]).
- A file watcher (Option C): left open in the follow-up to #648.
- Dynamic `textDocument/didSave` registration (`client/registerCapability`): not tracked, so a
  server that asks for save notifications only that way receives none.
- `didSave` from anywhere but the sweep and `get_workspace_diagnostics`: no other tool call sends
  it, and neither does the resync before a request.
- `didSave` in an untrusted workspace (`WorkspaceTrust::Untrusted`): it is never sent, since a
  save makes servers such as rust-analyzer run build scripts and proc macros.
- Edits to untracked files: they never bump the sweep epoch, so they re-pull no subscribed file.
- Notification payload changes: `notifications/resources/updated` stays URI-only; the client
  re-reads via `resources/read`.

## 2. User Stories

### US-001: Learn that my edit broke the build

AS A coding agent subscribed to `lsp-diagnostics://<file>`
I WANT a `resources/updated` after a pull observes that the file's diagnostics changed
SO THAT I re-read diagnostics only when something changed, instead of polling `get_diagnostics`.

**Acceptance criteria:**
```
GIVEN a session subscribed to a tracked rust-analyzer file whose initial publishes have settled
WHEN the file is edited on disk so that it gains a new error, and a tool call pulls its diagnostics
THEN the session receives a resources/updated for that URI before the pull returns (FR-008)
AND a following resources/read and get_cached_diagnostics both contain the new error
```

### US-002: Hear about the fix, not only the breakage

AS A coding agent
I WANT a notification when an error disappears after I revert or repair the file
SO THAT I know the file is clean without a speculative pull.

**Acceptance criteria:**
```
GIVEN the state after US-001 (error present, subscriber notified)
WHEN the file is reverted on disk and a tool call pulls its diagnostics
THEN the subscriber receives a resources/updated and a read returns no E0308
```

### US-003: Another tool call refreshes my subscription

AS A client with two MCP sessions (A calls tools, B only subscribes)
I WANT B to be notified when A's `get_diagnostics` observes new diagnostics
SO THAT sessions sharing one workspace do not each need to poll.

**Acceptance criteria:**
```
GIVEN sessions A and B, B subscribed to main.rs, A not subscribed
WHEN A calls get_diagnostics on main.rs and the result differs from the cached state
THEN B receives exactly one resources/updated for main.rs and A receives none
AND a session C subscribed only to util.rs receives nothing
```

### US-004: Quiet when nothing changed

AS A subscriber
I WANT no notification when a resync or pull produced identical diagnostics
SO THAT the stream carries signal only.

**Acceptance criteria:**
```
GIVEN a subscribed file with settled diagnostics
WHEN the same file is pulled N times with no content change
THEN the subscriber receives no resources/updated from those pulls
```

### US-005: Learn of an edit nobody pulled after (#648)

AS A coding agent subscribed to `lsp-diagnostics://<file>` that edits files with its own tools
I WANT a `resources/updated` within a few seconds of an on-disk edit, without calling a tool
SO THAT I need not poll `get_diagnostics` after each edit.

**Acceptance criteria:**
```
GIVEN a session subscribed to a tracked file
WHEN the file is edited on disk and no tool call touches it
THEN within the sweep interval the file is resynced and pulled, and the session receives exactly one
     resources/updated when the file's merged diagnostics changed
AND idle ticks send nothing and notify nothing
```

### US-006: Learn that another file's edit broke mine (#781)

AS A coding agent subscribed to `lsp-diagnostics://<file>`
I WANT a `resources/updated` when an edit to a different file of the same server changes my file's diagnostics, and when the server only produces them after a save
SO THAT I do not poll after each edit.

**Acceptance criteria:**
```
GIVEN a session subscribed to file B and a tracked, unsubscribed file A, both routed to one server
WHEN A is edited on disk, with or without a tool call
THEN the sweep resyncs A (and sends didSave when the server advertises it), and B is pulled once more
AND the session receives one resources/updated if B's merged diagnostics changed
AND idle ticks afterwards pull nothing
```

## 3. Design Options

The triggers in the issue are not mutually exclusive. Each option is scored on what it fixes.

| Option | What it does | Fixes | Does not fix | Cost / risk | Status |
|--------|--------------|-------|--------------|-------------|--------|
| **A. Publish pull results** | After `handle_diagnostics` gets a pull report, write it to `NotificationCache` as a pull-sourced entry and publish to subscribers if the merged view changed | cache/pull disagreement; subscriber notified when any session pulls (US-003); no new LSP traffic | an edit nobody pulls after (no trigger without a tool call); flycheck/push-only diagnostics still depend on the server | A pull/push source split in the cache; `Translator` reaches the session registry through `NotificationWiring`; version-race handling | shipped (#574) |
| **B. Send `didSave` after resync** | After `didChange` for a content-changed file, send `textDocument/didSave` so the server runs flycheck and pushes | server-driven push (flycheck included) with no cache semantics change | servers not advertising save support | Heavy side effect on the user's workspace (`cargo check` per save), must respect `TextDocumentSyncOptions.save` and `includeText` | shipped, sweep only (#781) |
| **C. Watch tracked files** | A file watcher over tracked (open) documents resyncs on change and then triggers B and/or A | the only option that works with no tool call at all | none of the above is free | New dependency, event storms, debounce, cross-platform parity; the previous watcher was removed | #648 |
| **D. React to `workspace/diagnostic/refresh`** | Treat the request as "re-pull the tracked files that have subscribers" | servers that refresh by request | servers that never send it | Needs an accurate `refreshSupport` capability; re-pull fan-out can storm | not shipped |
| **E. Subscription-driven re-pull** | While a file has subscribers, mcpls resyncs it with the disk every 2 s and pulls it when the resync produced a state the cache holds no pulled report for; publishes on change | works with no watcher; bounded by windows over subscribed and companion files; an on-disk edit of the file itself, flycheck-only diagnostics (with B) and cross-file staleness (FR-022) | latency equals the sweep interval | One sweep task, one job per server, a per-state attempt memo, a per-server epoch | shipped (#648, #781) |

> [!success] Decisions
> - **Option set**: A, E and B from the sweep, and B from `get_workspace_diagnostics` since #1162 (FR-023). Triggers: a tool call that pulled (US-001, US-003) and the sweep (US-005, US-006). Options C and D are not shipped.
> - **FR-002 and pushes**: change detection applies to pull writes only. Every accepted push still notifies as before (FR-007).
> - **Freshness bound**: the notification is enqueued before the pull's tool call returns (FR-008).

## 4. Functional Requirements

The EARS requirements below hold for any chosen option. Option-specific requirements are marked.

| ID | Requirement | Priority |
|----|------------|----------|
| FR-001 | WHEN the diagnostics a read of a tracked file would return (the merged view `get_cached_diagnostics` and `resources/read` expose) change for any reason other than a `didClose` or server respawn, THE SYSTEM SHALL publish `resources/updated` for that file's URI to every session subscribed to it | must |
| FR-002 | THE SYSTEM SHALL decide "changed" for a pull write by comparing the merged view before and after the write, so a write that leaves the merged view identical (same diagnostics, same order-insensitive set) SHALL NOT notify | must |
| FR-003 | WHEN `get_diagnostics` obtains a full pull report for a file, THE SYSTEM SHALL make that report visible to `get_cached_diagnostics` and `resources/read` for the file, so the three read paths agree at the same point in time | must |
| FR-004 | WHEN a pull report is stored, THE SYSTEM SHALL keep it as a source distinct from pushed diagnostics, so a push does not erase pull-sourced diagnostics and a pull does not erase flycheck-sourced pushed diagnostics, and a read returns their union. Pulled diagnostics come first and are never collapsed among themselves; a pushed diagnostic is dropped when it is the same problem as a pulled one (both carry a `code`, equal severity and code, and the ranges overlap or start within 3 lines, per [[bridge/004-get-diagnostics-flycheck-gap/spec\|bridge/004]]; otherwise equal range, severity, message and code), or an exact duplicate of an earlier pushed one. Severity (none reads as information) and code (an integer reads as its decimal string) are compared as `get_diagnostics` reports them. The union is ordered by a stable sort on range. | must |
| FR-005 | WHEN a pull report arrives after the document was resynced to another version while the request was in flight, after a pull issued later already stored its report, or after the server's diagnostics were cleared (respawn), THE SYSTEM SHALL discard it for the cache, SHALL NOT publish, and SHALL still return it to the caller. The version comparison is best effort: the tracker is read under its own lock and a resync marks the new version after `didChange` is enqueued | must |
| FR-006 | WHEN a pull request fails (timeout, `-32601`, `ContentModified`) or answers with an `unchanged` or partial report, THE SYSTEM SHALL leave the cache and subscribers unchanged | must |
| FR-007 | WHILE a server pushes after every change, THE SYSTEM SHALL behave as before for that server: one `resources/updated` per accepted publish, including re-publishes with identical content. FR-002 applies to pull writes only; a push is never suppressed and never changes which URIs are notified for the pushed file itself; an eviction the push causes adds one notification for the evicted file (FR-013) | must |
| FR-008 | WHEN a pull changes the merged view of a subscribed file, THE SYSTEM SHALL enqueue the notification before the pull's tool call returns | must |
| FR-009 | Option B (`didSave` after resync) | shipped from the sweep and, since #1162, `get_workspace_diagnostics`, see FR-023 |
| FR-010 | Option C (file watcher) | not shipped |
| FR-011 | Option D (`workspace/diagnostic/refresh`) | not shipped |
| FR-012 | THE SYSTEM SHALL store pull-sourced entries under the same global budgets as pushed ones (`MAX_DIAGNOSTIC_ENTRIES`, `MAX_DIAGNOSTICS_ENTRY_BYTES`, per-owner fair-share eviction, #266, #276, #284). The pulled slot (one per file, canonical URI) is not counted toward `MAX_SOURCES_PER_FILE`, so a file holds at most 8 pushed slots plus one pulled slot; a pull write never evicts a slot of the file it writes | must |
| FR-013 | WHEN a pull or push write evicts the entry of another file, THE SYSTEM SHALL publish `resources/updated` for the evicted file so its subscribers re-read (#649). The write returns the evicted files and the caller publishes after the cache lock is released | should |
| FR-014 | THE SYSTEM SHALL deliver every publication through the existing per-session `Delivery` (coalescing pending-URI set plus capacity-1 doorbell), never awaiting a peer from the publishing task | must |
| FR-015 | THE SYSTEM SHALL publish only to sessions that subscribed to the exact file URI (or a `subscriptions/listen` stream that listed it); a pull, resync or `didSave` caused by session A SHALL NOT notify, expose or delay any other session beyond the notification FR-001 prescribes for that session's own subscriptions. Server work that a `didSave` started on behalf of session A (a flycheck) is server load, not a delay in any session's delivery | must |
| FR-017 | WHILE at least one session or `subscriptions/listen` stream is subscribed to the `lsp-diagnostics://` resource of a tracked file, THE SYSTEM SHALL resync that file with the disk and, when the resync leaves the document at a state (opening, synced version) that the file's pulled slot does not answer and that the sweep has not pulled already, pull it through the path `get_diagnostics` uses (FR-002..FR-008 apply unchanged), at most every 2 seconds; a pull that failed is retried on later ticks, at most 3 times per document state | must |
| FR-018 | THE SYSTEM SHALL sweep only tracked documents, SHALL NOT open an untracked file on a subscriber's behalf, and SHALL visit at most 64 files per tick, continuing from where the previous tick stopped | must |
| FR-019 | THE SYSTEM SHALL NOT respawn, restart, wait for or send anything to a server that is dead, initializing, restarting or failed on behalf of the sweep; a server that does not pull, or whose pull support is still unknown (advertises no provider and has not answered a pull), receives the resync only: the sweep never probes, so only a tool call's pull can settle a server to push-only | must |
| FR-020 | THE SYSTEM SHALL run the sweep of one server's files as one job at a time, so a server that stops answering stalls only its own files, and SHALL stop every job when the server shuts down | must |
| FR-021 | THE SYSTEM SHALL read the stamp of a state from the cache's pulled slot (not from sweeper-local first-sighting state), so an edit made before the first tick, while nobody was subscribed, or across a re-subscription is still pulled once | must |
| FR-022 | WHILE at least one session or stream subscribes to a tracked file routed to a server, THE SYSTEM SHALL also resync, without pulling, the tracked unsubscribed files routed to that server (companions): the 256 most recently used, visited at most 32 per tick in path order resuming after the last path visited, after the tick's subscribed files. A companion resync SHALL NOT change the file's LRU position and SHALL NOT open a file the tracker no longer holds. WHEN a visit finds a file's text changed (by the sweep's own resync or by a tool call's; opening an evicted file again with the same text is no change), THE SYSTEM SHALL send `didSave` per FR-023 and advance the epoch of the file's server, comparing with what the sweep last saw of the file, which it keeps for the 256 most recently visited files it no longer visits (bridge/016), and a subscribed file SHALL be pulled again when its server's epoch moved since its last pull attempt, under FR-017's retry cap and at most 8 such epoch-driven pulls per server per 2 s window (the rest wait for a later tick), except that a file whose own state moved and whose pulled slot already answers it is not pulled | must |
| FR-023 | WHEN a sweep visit finds a file's content changed, within one opening or by the file being opened again, THE SYSTEM SHALL, outside `WorkspaceTrust::Untrusted`, send `textDocument/didSave` for it, before any pull, only if the server's `textDocumentSync.save` advertises it: `save: true` or `SaveOptions`, with the text only when `includeText` is true. The bare `TextDocumentSyncKind` form, an absent capability and `save: false` advertise nothing. THE SYSTEM SHALL advertise `textDocument.synchronization.didSave` without dynamic registration, SHALL track no dynamic `didSave` registration and SHALL NOT send `didSave` from a tool call other than `get_workspace_diagnostics`. For the sweep, the subscriber condition holds because it visits only servers with a subscribed file. WHEN `get_workspace_diagnostics` resyncs the open documents (mcp/001 FR-017), THE SYSTEM SHALL, under the same trust and capability gates and whether or not anything is subscribed, send `didSave` for each document whose new content the server got by `didChange` and has not been told is saved, including one resynced by an earlier tool call. The two paths keep separate records, so a change that both observe can be announced twice | must |
| FR-016 | WHEN the routed diagnostics server for a file has failed to start, is initializing, or has been marked `push_degraded` and no pull is possible, THE SYSTEM SHALL keep the existing mcp/002 FR-009..FR-012 behavior and SHALL NOT fabricate notifications | must |

### Files on network shares (#1034)

A file on a network share is subscribed by the client under an authority-free spelling (such as a
mapped drive), while the server and the cache name it `file://host/share/...`.

| ID | Requirement | Priority |
|----|------------|----------|
| FR-024 | WHEN a subscription resolves to a file on a network share THE SYSTEM SHALL record with it the share file (lowercase host and decoded path, case-folded on Windows) and its diagnostics cache key, and the pump and the disk sweep SHALL deliver updates for that share file to the subscription under the client's spelling. A repeated subscription replaces the record, so a remapped drive follows the new share. No separate map exists: only live subscriptions are searched, so the subscription bound applies and nothing remains after unsubscribe | must |
| FR-025 | A server-supplied `file://host/...` URI SHALL be admitted only by a lexical check with no filesystem access: the host equals (ASCII case-insensitively) the host of a canonical network-share root, and the percent-decoded path, split on `\` and `/`, lies under that root by components. The share name compares case-insensitively, other components do so on Windows only. A component made only of dots and spaces (including `.` and `..`) or containing `:`, `?` or NUL is refused. Only an admitted URI is canonicalized, and containment is checked again on the result | must |
| FR-026 | A URI naming any other host SHALL be dropped without any filesystem call. Rejection of a host in a client-supplied URI is unchanged, and listing share files in `resources/list` is out of scope | must |

> [!note]
> The lexical rules are tested on every platform. Delivery through a real share was not run
> locally; it relies on a Windows CI test that runs only where the loopback share is reachable.

## 5. Non-Functional Requirements

| ID | Category | Requirement |
|----|----------|-------------|
| NFR-001 | Notification volume | A single content change yields at most one `resources/updated` per subscribed session and subscribed file whose merged view changed, regardless of how many pulls, resyncs, `didSave`s or publishes the change triggers (coalescing by FR-002 plus `Delivery`'s pending set); a change to file A can notify the subscribers of another file B of the same server. Pulling an unchanged file 100 times yields zero. |
| NFR-002 | Notification storm bound | A bulk change (e.g. `git checkout` touching 1,000 files with 100 tracked) produces at most one notification per subscribed tracked URI and at most `MAX_SUBSCRIPTIONS` (1,000) per session; trigger work (resyncs, pulls, `didSave`s) is bounded by the sweep's windows (64 subscribed files, 32 companions of a set of 256 per tick) and caps, not by the event count or the tracked-document limit. |
| NFR-003 | Per-session isolation | Notification delivery state is per session (mcp/002 FR-006). A stalled or slow session cannot delay or lose another's update; a session that did not subscribe never sees a URI. Sessions share one translator, notification cache and set of workspace roots, so a pulled report is readable by every session through the cache reads (FR-003); only the notification is URI-only and limited to the files a session subscribed to. |
| NFR-004 | Cache budget | Pull-sourced entries never raise the cache above its existing global bounds (1,000 entries, 1 MiB per entry, 8 sources per file). A pull-only server (one that never pushes) must not be able to evict another server's entries beyond its fair share. |
| NFR-005 | Lock discipline | Cache writes follow the pump's rule: the cache lock is never held across an LSP round trip, and a pull-sourced write takes it only for the store (as `handle_diagnostics` already does for its read). |
| NFR-006 | LSP load | The feature adds at most one answered pull per subscribed tracked file per (opening, document version, server epoch), up to 3 more for failed ones, plus the `didChange` of a resync and at most one `didSave` per changed file visited; it adds none for a file that has not changed, however many ticks pass. Without a subscriber it adds no traffic. (Option D, not shipped, would add at most one re-pull per tracked file per refresh.) |
| NFR-007 | Cost containment | `didSave` makes servers re-run their on-save checks (rust-analyzer: `cargo check`, build scripts, procedural macros) after each edit while a file of that server is subscribed; the frequency, not the risk class, is new. It is bounded by the two windows and sent only to a server that advertises it. The sweep does nothing while nothing is subscribed, and its memo is bounded by the subscribed files and the companion set. `get_workspace_diagnostics` starts the same checks for documents changed since their last save, without any subscription; the call does not wait for them, but a later request that waits for the server to finish its work can. |
| NFR-008 | Type safety | Pull-versus-push provenance is a closed typed enum on the cache entry, not a string or boolean flag; the changed/unchanged decision returns a typed outcome the pump and the tool path consume exhaustively. |
| NFR-009 | Compatibility | `notifications/resources/updated` payload, `resources/read` schema, `get_cached_diagnostics` and `get_diagnostics` tool schemas are unchanged (no `tool_surface.json` change). |
| NFR-010 | Merge cost | Merging a file's sources costs a lookup per pushed diagnostic (comparison grouped by normalized `(severity, code)`), not a scan of the pulled ones; a file at the entry cap merges in well under a second, since every read path runs the merge on a runtime worker |

## 6. Data Model

| Entity | Description | Key attributes |
|--------|-------------|----------------|
| Diagnostics entry | Cached diagnostics for one published URI, owned by one server | URI key, owner `ServerId`, document `version`, diagnostics list, order sequence |
| Diagnostics source | Provenance of an entry's content: pushed by the server or obtained by pull | closed enum `{Pushed, Pulled}`; `source` tags are server-specific and not modelled |
| Merged view | Union of one file's sources across its canonical and alias URIs (`DiagnosticSources::merge`), what every read returns | list, count, canonical file key |
| Change outcome | Result of a cache write | `Changed` / `Unchanged` (typed, drives publish) |
| Subscription | Per-session set of subscribed URIs (cap `MAX_SUBSCRIPTIONS`) with a coalescing `Delivery` | session id, URI set, pending set |
| Trigger (option-dependent) | What produced the write | pull observation, `didSave`-induced push, watcher resync, refresh re-pull |

## 7. Edge Cases and Error Handling

| Scenario | Expected behavior |
|----------|-------------------|
| File edited while a pull is in flight | The late pull report carries an older version than the tracker's; it is discarded (FR-005); the newer resync's own pull/push publishes |
| Pull returns `unchanged` (`RelatedUnchangedDocumentDiagnosticReport`) | Not stored and not published; the result is the cache view. `previous_result_id` stays `None`, so a server answers full reports, which is what change detection needs |
| Pull returns partial result (`DocumentDiagnosticReportPartialResult`) | Not stored, not published (current code treats it as empty) |
| Pull and push both report the same error | One entry in the merged view per FR-004's dedupe rule; no double notification |
| Pull says clean but flycheck-sourced push diagnostics exist | The merged view still contains the pushed warnings (the bridge/004 guarantee holds); only the pull-sourced slot is replaced |
| Reverting the file removes the only error | Merged view changes from one item to none: notify (US-002); the empty entry follows the existing empty-entry eviction preference (#284) |
| Server not pull-capable (push-only, `-32601`) | No pull-sourced write; behavior identical to today (FR-006, FR-007) |
| Server `push_degraded` (respawned, pump dark) | The cache cannot be fresh by push; a pull-sourced write is the only freshness path and is the case most helped by this feature. Pull writes proceed as usual and notifications carry no flag; the read-side `push_notifications_degraded` flag is unchanged |
| File outside the workspace or symlink alias | Same `PublishedDiagnosticsUri` canonicalization as push (mcp/002, #552); a pull for an alias writes under its canonical file key. A push published under a spelling of the same path that differs from the canonical key (percent-encoding, drive case) is stored as an alias source of the canonical key, so a read through the canonical URI finds it (#1072) |
| Many subscribed files, one bulk resync | One resync/pull per tracked file; one notification per subscribed URI per session; trigger concurrency bounded (NFR-002) |
| Subscriber on a file the tracker has not opened | Subscribing does not open the document, and neither does the sweep (FR-018). The first pull by a tool call opens it and notifies |
| Session disconnects mid-delivery | Handled by existing `Target::send` / `TargetClosed` path; no change |
| `didSave` sent to a server that closes the document on save semantics | Not applicable: sent only per FR-023's capability gate |
| An edit to a file the tracker does not hold | No `didSave`: it is sent only for a content change a visit observes (FR-023); the first visit of a file is a baseline |
| A file opened again (evicted and reopened, so its server receives `didOpen`) | `didSave` is sent when a visit observes the new opening, as for an edit (FR-023); under `WorkspaceTrust::Untrusted` none is sent |
| A file resynced by a tool call while outside the companion set (memo trimmed, tracker state already current) | Known limitation: the next visit sees no change, so the sweep sends no `didSave`; the next `get_workspace_diagnostics` does (FR-023) |
| A server that registers `textDocument/didSave` dynamically | Receives none: only the static `textDocumentSync.save` is read (FR-023) |
| A tracked companion evicted between selection and visit | The probe finds it untracked and skips it; it is not opened again (FR-022) |
| `git checkout` rewrites 300 tracked files | Visited through the windows over several ticks; each changed file is saved once and its server's epoch advances; subscribed files are pulled again when visited |
| Cache cap reached while many subscribed files are pulled | Eviction per FR-012; the evicted files' subscribers are notified (FR-013) |
| A push carries a document version newer than the pulled slot's | The pulled slot is dropped, since its content is older than what the server last said |
| A push has no version, or an equal or lower one | The cache compares with the document's synced version in the tracker (`DocumentSync`, read for the server owning the pulled slot): any push, with an equal, a lower or no version, drops the pulled slot when the tracked document is no longer at the pulled version (it moved on, or a reopened document restarted at a lower one) or is not open, and also when the document was closed or evicted and reopened since the pull, even at the same version number (the cache remembers which opening the pull answered). While the document is still at the pulled version the slot stays: servers that push and pull the same version keep both slots, and a versionless flycheck push must not erase the pulled native diagnostics (bridge/004). Without an attached tracker only a newer pushed version drops the slot (#670). A push racing the tracker's `mark_synced` after a `didOpen` can read the document as not open and drop a pulled slot early; the next pull restores it |
| A pull is answered while the server is still indexing | Stored like any other; every read path already carries `indexing_in_progress` and the next pull corrects the slot with one notification |
| First pull after startup, eviction or respawn | Change detection compares merged views, so the first pull is a change only when the merged view differs from what a read returned before. Volatile `data` fields read as a change on every pull |
| Same code within 3 lines | The dedupe ignores the message, the bridge/004 heuristic: two distinct errors with one code starting within 3 lines are shown once, with the pulled message |
| Pulled `relatedInformation` and `data` | `resources/read` returns the stored LSP diagnostics as the server sent them (`data` redacted), so a pulled `relatedInformation` location can name a path outside the workspace roots, exactly as a pushed one can |
| A pull-only file | `has_diagnostics` and the `subscriptions/listen` replay hold after a pull alone: a subscriber attaching then gets exactly one replayed update |

### Differences in `get_diagnostics` output

Compared with merging the cache into the pull at read time, results differ in four documented ways: items are ordered by the cache merge's stable `(start, end)` sort, so items with an equal start can reorder; pull items are bounded like pushed ones (256 KiB per message, 1 MiB per entry, keeping the most severe items when cut); identical pull items are not collapsed; and a failed pull falls back to a view that includes the last stored pulled slot, which may come from an older document version.

## 8. Success Criteria and Acceptance Tests

| ID | Criterion | Verification |
|----|-----------|--------------|
| SC-001 | Reproduction from the issue: after an appended error and one `get_diagnostics`, the subscriber receives a `resources/updated` within FR-008's bound, and `get_cached_diagnostics` and `resources/read` contain E0308 | Live test, release build, rust-analyzer, stdio |
| SC-002 | Reverting the file and pulling again notifies the subscriber and removes E0308 from all read paths | Live test |
| SC-003 | Three HTTP sessions (A and B on `main.rs`, C on `util.rs`): a pull that changes `main.rs` notifies A and B exactly once each and C never | Real-socket integration test with a sentinel push for `util.rs` |
| SC-004 | 100 consecutive pulls of an unchanged file yield zero notifications | Unit test on the change-outcome and a live count |
| SC-005 | A push-every-change server (existing mock/pyright path) sees unchanged notification counts versus the pre-change baseline | Existing pump tests plus a regression case |
| SC-006 | A pull racing an edit never publishes a stale report | Unit test moving the tracker's synced version while the request is in flight |
| SC-007 | Writing pull-sourced entries for 1,100 distinct files stays within `MAX_DIAGNOSTIC_ENTRIES` and does not evict another server's entries below its fair share | Unit test on `NotificationCache` |
| SC-008 | A flycheck-sourced pushed warning survives a clean pull and a later pull-sourced error survives a push | Unit test |
| SC-009 | A stalled session does not delay another session's notification (mcp/002 FR-006 test shape extended to pull-triggered publishes) | Integration test |
| SC-010 | The sweep sends `didSave` exactly once after the `didChange` of a changed file, with the text only when `includeText` is true, and never to a server that did not advertise it (Kind form, absent, `false`) | `diagnostics::sweep_tests` and `translator::save_support` unit tests |
| SC-011 | An edit made before the first tick, while nobody was subscribed, or across a re-subscription notifies once; 100 idle ticks pull nothing; a state whose report is not stored is pulled once | `runtime::disk_sweep` and `diagnostics::sweep_tests` unit tests |
| SC-012 | A server that never answers stalls only its own files; a dead server is neither respawned nor sent anything | `runtime::disk_sweep` and `diagnostics::sweep_tests` unit tests |
| SC-013 | A pull dropped right after its report was stored still delivers the notification | `diagnostics::sweep_tests` unit test |
| SC-014 | With 300 tracked files a subscribed file's own edit is pulled on the next tick; an edit to an unsubscribed companion, by the sweep or by a tool call, pulls the subscribed file of the same server once; 100 idle ticks pull nothing | `runtime::disk_sweep` unit tests |
| SC-015 | A companion visit leaves the LRU order unchanged, an evicted companion is not reopened, the companion windows resume after the last path visited and cover the set, and the memo holds only subscribed and companion files | `diagnostics::sweep_tests`, `bridge::state` and `runtime::disk_sweep` unit tests |

## 9. Agent Boundaries

### Always (without asking)
- Run the pre-commit gate (fmt, clippy `-D warnings`, nextest, rustdoc) and add tests with every behavior change.
- Reuse `PublishedDiagnosticsUri`, `DiagnosticSources::merge`, `Delivery` and the cache's eviction machinery rather than adding a parallel store.
- Update `.local/testing/` playbooks, `coverage-status.md` and regression documents for the changed behavior; do not edit `continuous-improvement.md`.
- Add a `CHANGELOG.md` entry under `[Unreleased]`, one line, ending with the PR link.

### Ask first
- Adding a dependency (`notify` for Option C) or a new CLI/config option (e.g. `--diagnostics-didsave`, watcher ignore list).
- Sending `didSave` from anywhere but the sweep and `get_workspace_diagnostics`, or without the FR-023 gate: it triggers real `cargo check` runs in the user's workspace.
- Changing the notify-on-every-publish behavior for push servers (FR-007), which alters mcp/002 FR-004 and its test expectations.
- Changing `Translator`'s constructor or ownership to reach the session registry.

### Never
- Modify `notifications/resources/updated` payload or tool/resource schemas without a spec change.
- Hold the `NotificationCache` lock across an LSP round trip or a peer send.
- Let a pull write erase pushed flycheck diagnostics (regresses bridge/004).
- Notify a session for a URI it did not subscribe to, or let one session's stall block another.
- Write specs under `.local/specs/`.

## 10. Decisions

All questions of the draft are resolved:

- Option set: A only; the trigger is a tool call that pulled (#648 and #781 cover the rest: the sweep, `didSave` from the sweep, cross-file refresh).
- No notification is required without a tool call.
- Freshness bound: the notification is enqueued before the pull returns.
- FR-002's change detection applies to pull writes only; pushes keep notifying on every accepted publish.
- Provenance is the closed enum `{Pushed, Pulled}`; dedupe follows FR-004.
- `file_watcher` is not reintroduced; rust-analyzer's `workspace/diagnostic/refresh` behavior is moot while Option D is not shipped.
- Subscribing does not open the document.
- Eviction of a subscribed entry is announced for pull-triggered and push-triggered evictions alike (#649); protecting subscribed entries from eviction was rejected because it breaks the fair-share and aggregate bounds.
- `previous_result_id` stays `None`.
- Sweep extension (#781): subscribed files are swept first with the 64-file window and cursor, so a file's own edit keeps its latency; companions have their own window and a path-keyed cursor, and are resynced with a probe that never touches the LRU order and never re-tracks. A per-server epoch, advanced by any observed change, makes subscribed files due for a pull; pulls never advance it, so there is no feedback loop.
- `didSave` is sent from the sweep, once per changed file visited (the flycheck of the earlier save of a file is cancelled by rust-analyzer), and from `get_workspace_diagnostics` for open documents changed since their last save (#1162), in both cases only when the static capability asks for it; the client advertises `synchronization.didSave` without dynamic registration.
- Cache representation (#693): a cached entry carries one `Origin`, either pushed (with its URI spelling) or pulled (with ticket, tracked opening and the document version it was requested at), so pull bookkeeping cannot outlive its slot and a pulled report is always versioned. Document versions and openings are the `DocumentVersion` and `Opening` types, never bare integers. Push and pull writes share one eviction routine (`make_room`): a write that finds nothing to evict is dropped and leaves the server's eviction overflow as it was.
- Severity (#693): `ReportedSeverity` is the single severity order for the report and the size cap; a diagnostic without a (recognized) severity counts as information in both, so the cap no longer drops it before hints.

## 11. See Also

- [[constitution]] — project principles
- [[MOC-specs]] — all specifications
- [[mcp/002-mcp-resources-diagnostics/spec|mcp/002]] — subscription and delivery model (FR-004, FR-006..FR-012)
- [[bridge/002-document-tracker-synchronization/spec|bridge/002]] — lazy disk-staleness sync, `didChange`
- [[bridge/004-get-diagnostics-flycheck-gap/spec|bridge/004]] — pull/push merge on read
- [[lsp/005-lsp-content-modified-retry/spec|lsp/005]] — `ContentModified` on pulls racing edits
- [[mcp/009-speculative-edit-diagnostic-preview/spec|mcp/009]] — in-memory edits, flycheck and watcher caveats
- Code: `runtime/pump.rs` (`diagnostics_pump`, `PumpWiring::publish_changed`), `bridge/notifications.rs` (`store_pulled_diagnostics`, `DiagnosticSources::merge`, budgets), `bridge/translator/diagnostics.rs` (`handle_diagnostics`), `bridge/translator/diagnostics/sweep.rs` (`SweepMemo`, `sweep_file`), `bridge/translator/save_support.rs` (`SaveSupport`), `runtime/disk_sweep.rs` (windows, companions), `mcp/session.rs` (`Delivery`)
