---
aliases:
  - On-demand server start
  - Idle stop
  - Dormant servers
tags:
  - sdd
  - spec
  - enhancement
  - lsp
  - lifecycle
created: 2026-11-30
status: implemented
related:
  - "[[constitution]]"
  - "[[lsp/001-lsp-server-lifecycle-and-respawn/spec|lsp/001-lsp-server-lifecycle-and-respawn]]"
  - "[[lsp/009-incremental-server-registration/spec|lsp/009-incremental-server-registration]]"
  - "[[lsp/015-workspace-did-change-watched-files/spec|lsp/015-workspace-did-change-watched-files]]"
  - "[[lsp/016-doctor-command/spec|lsp/016-doctor-command]]"
  - "[[mcp/005-tool-capability-discoverability/spec|mcp/005-tool-capability-discoverability]]"
  - "[[mcp/008-manual-lsp-server-restart/spec|mcp/008-manual-lsp-server-restart]]"
  - "[[bridge/017-workspace-symbol-multi-server-fanout/spec|bridge/017-workspace-symbol-multi-server-fanout]]"
  - "[[runtime/003-workspace-supplied-code-execution/spec|runtime/003-workspace-supplied-code-execution]]"
---

# Feature: Start a language server on first use and stop an idle one

> [!info] Metadata
> **Type**: enhancement
> **Priority**: P3
> **Author**: Andrei G.
> **Issue**: #975

> [!success] Implementation status (2026-11-30)
> Implemented. Verified on macOS (unit, acceptance and live runs over stdio and HTTP, real
> pyright and rust-analyzer, doctor and untrusted mode). Unit tests pass in CI on Linux, macOS and
> Windows; the process-level acceptance tests are Unix only.

## 1. Overview

### Problem Statement

Every configured server was started with mcpls and kept running for the whole session, so a
server for a language the client never touches still cost a process, memory and indexing time.

### Goal

An operator can defer a server's start to the first request that needs it and stop a server after
a period without requests, while every answer stays honest about a server that is not running.

### Out of Scope

- Changing the default: servers still start with mcpls.
- Starting a server from a cache read, or from a fan-out search (except the servers of a `per_root` entry that runs several, [[lsp/018-per-root-server-instances/spec|lsp/018]]).
- Keeping a server alive because a client subscribes to its diagnostics.
- Any key that relaxes untrusted-workspace mode.

## 2. User Stories

### US-001: A server starts when first needed

AS AN operator of a multi-language workspace
I WANT a server to start only when a tool needs it
SO THAT unused languages cost nothing.

```
GIVEN a server with start = "on_demand"
WHEN mcpls starts
THEN no process is spawned for it
WHEN a tool call on one of its files arrives
THEN it is started once and the call is answered, or reports that the server is still initializing
```

### US-002: An idle server is stopped

AS AN operator of a long session
I WANT an idle server stopped
SO THAT its memory is freed.

```
GIVEN a running server with idle_stop_seconds = 60 and no request for longer than that
WHEN the idle check runs
THEN the server is stopped, its subscribers are told once per subscribed file,
 AND the next request that needs it starts it again
```

## 3. Functional Requirements

| ID | Requirement | Priority |
|----|------------|----------|
| FR-001 | THE configuration SHALL accept per server `start` (`eager`, the default, or `on_demand`) and an optional `idle_stop_seconds` from 60 to 86,400, which applies to eager and on-demand servers. An unknown value or an out-of-range number is a configuration error | must |
| FR-002 | AN on-demand server SHALL be registered as dormant at startup, after untrusted-workspace planning, so a refused server is never startable. A dormant server counts as settled, is not awaited at startup and keeps its routes | must |
| FR-003 | WHEN a request with a single route needs a dormant server THE SYSTEM SHALL start it and wait up to the indexing-ready timeout from the call start. This includes `workspace_symbol_search` when only one server is eligible. Concurrent callers share one spawn. A start still running at the deadline continues and the call reports that the server is initializing | must |
| FR-004 | WHEN a start fails, panics or is aborted THE SYSTEM SHALL return the server to dormant, report the failure to the waiters and apply the crash-loop backoff; a later request within the backoff reports the server unavailable and one after it starts it again. In no exit path does a server stay in a starting or stopping state | must |
| FR-005 | A start SHALL go through the same contained spawn as startup and respawn, including untrusted-workspace vetting. Before the notification delivery is wired the call reports that the server is initializing and the server stays dormant | must |
| FR-006 | WHEN a server has been idle longer than its `idle_stop_seconds` THE SYSTEM SHALL stop it only if it is running, no call holds it, no request to it is in progress and no respawn or restart is in flight. A request sent or completed counts as activity; document synchronization and file-change notifications do not. The check runs every quarter of the shortest bound, between 5 and 60 s, and no check runs when no server sets a bound | must |
| FR-007 | A call arriving while a server is stopping SHALL wait for the stop and then start it. Every request of one tool call is covered by one hold on the server | must |
| FR-008 | AFTER an idle stop THE SYSTEM SHALL drop the server's tracked documents, cached diagnostics, indexing state and file-watch registrations and publish one update per subscribed file | must |
| FR-009 | A fan-out SHALL NOT start a dormant server: `workspace_symbol_search` lists it with the outcome `not_started` (one starting reads `initializing`). The servers of a `per_root` entry that runs several are the exception: the search starts them ([[lsp/018-per-root-server-instances/spec\|lsp/018]] FR-009) | must |
| FR-010 | `get_tool_support` SHALL report a dormant route as `not_started` with reason `on_demand` and SHALL treat its capabilities as unknown: the tool coverage is `unknown` when no route supports the tool, `some` when another route does. Routes that failed to start or were refused still count as unsupported | must |
| FR-011 | `get_cached_diagnostics` and the diagnostics resource of a file whose server is dormant SHALL fail with the retryable error `-32055` naming the server and how to start it, and SHALL NOT start it. Subscriptions treat a dormant server as one that is still initializing | must |
| FR-012 | `restart_server` without `servers` SHALL leave dormant servers alone and report them `not_running`. Naming a dormant server starts it: the crash-loop backoff is bypassed ([[mcp/008-manual-lsp-server-restart/spec\|mcp/008]] FR-008), and the manual restart cooldown applies, so the answer can be `throttled`. A start already under way is joined without throttling; a start past the deadline reads `initializing`; a failure reports the underlying cause | must |
| FR-013 | `mcpls doctor` SHALL ignore `start` and start, check and stop every admitted server, and SHALL apply neither `idle_stop_seconds` nor `client_file_watching`: no idle check and no watcher run, and the report shape is unchanged | must |
| FR-014 | AT shutdown THE SYSTEM SHALL wait for starts and stops in flight within the shutdown grace and abort them after it; a start that completes during shutdown discards its server | must |

## 4. Non-Functional Requirements

| ID | Category | Requirement |
|----|----------|-------------|
| NFR-001 | Type safety | Start policy, idle bound, dormant cause and transition kind are closed types |
| NFR-002 | Compatibility | With neither key set, behaviour is unchanged |
| NFR-003 | Payload size | The additions to `tools/list` stay within the budget of [[mcp/014-tools-list-payload-size/spec\|mcp/014]] |
| NFR-004 | Concurrency | No server-table lock is held across an await |

## 5. Data Model

| Entity | Description | Key Attributes |
|--------|-------------|----------------|
| Start policy | When a server is started | eager, on demand |
| Dormant server | Configured and not running | spawn configuration, cause (never started, idle-stopped) |
| Transition | A start or stop in flight | kind, spawn configuration, completion signal |
| Hold | One tool call's use of a server | released when the call ends |

## 6. Edge Cases and Error Handling

| Scenario | Expected Behavior |
|----------|-------------------|
| Two first calls at once | One process; both answered |
| Start slower than the deadline | The call reports initializing; a later call succeeds |
| Start fails | The call reports the failure; the server is dormant under backoff |
| Panic during a start | Server dormant, waiters get a failure, next call after the backoff starts it |
| Call during an idle stop | Waits, then starts the server |
| Call in progress across an idle check | Not stopped |
| Subscription to an idle-stopped server | Told to re-read, which says the server starts on demand |
| Shutdown during a start or stop | No child process left |
| Untrusted workspace, refused server | Never dormant, never started |

## 7. Success Criteria

| ID | Metric | Target |
|----|--------|--------|
| SC-001 | Processes spawned at startup for on-demand servers | 0 |
| SC-002 | Processes spawned by concurrent first calls to one server | 1 |
| SC-003 | Fan-out searches and cache reads that spawn a process, outside `per_root` entries that run several servers | 0 |
| SC-004 | Child processes left after shutdown during a start or stop | 0 |

## 8. Agent Boundaries

### Always (without asking)
- Route every start through the contained spawn used by startup and respawn.
- Run the full pre-commit suite.

### Ask First
- Changing the default start policy or the bounds of `idle_stop_seconds`.
- Letting any new read start a server.

### Never
- Start a server refused by untrusted-workspace planning.
- Add an environment variable or key that relaxes untrusted-mode behavior.

## 9. See Also

- [[constitution]] — project principles
- [[MOC-specs]] — all specifications
- [[lsp/001-lsp-server-lifecycle-and-respawn/spec|lsp/001]] — respawn and backoff
- [[lsp/015-workspace-did-change-watched-files/spec|lsp/015]] — file watching, whose registry dies with the connection
- [[lsp/016-doctor-command/spec|lsp/016]] — doctor
- [[mcp/008-manual-lsp-server-restart/spec|mcp/008]] — manual restart, amended for dormant servers by FR-012
- [[mcp/005-tool-capability-discoverability/spec|mcp/005]] — tool support reporting, amended by FR-010
- [[bridge/017-workspace-symbol-multi-server-fanout/spec|bridge/017]] — fan-out outcomes, amended by FR-009
