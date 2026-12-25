---
aliases:
  - "Per-root server instances"
  - "One server per root"
tags:
  - sdd
  - spec
  - enhancement
  - lsp
  - lifecycle
created: 2026-12-25
status: implemented
related:
  - "[[constitution]]"
  - "[[config/001-config-discovery-and-heuristics/spec|config/001]]"
  - "[[lsp/001-lsp-server-lifecycle-and-respawn/spec|lsp/001]]"
  - "[[lsp/016-doctor-command/spec|lsp/016]]"
  - "[[lsp/017-on-demand-server-start-and-idle-stop/spec|lsp/017]]"
  - "[[mcp/008-manual-lsp-server-restart/spec|mcp/008]]"
  - "[[bridge/017-workspace-symbol-multi-server-fanout/spec|bridge/017]]"
  - "[[runtime/003-workspace-supplied-code-execution/spec|runtime/003]]"
---

# Feature: One server per workspace root

> [!info] Metadata
> **Type**: enhancement
> **Priority**: P2
> **Issue**: #1144

## Overview

Some language servers, phpactor among them, have no workspace folder support and index only the root they are given as `rootUri`, so files under later workspace roots are not covered. A server entry with `root_uri = "per_root"` runs one server (an instance) for each workspace root that matches it. An instance is an ordinary server with its own id.

Out of scope: choosing the split from advertised capabilities; configuring the instance limit.

## User Story

AS A user with several PHP projects as workspace roots I WANT each one indexed by its own server SO THAT code intelligence works in every root.

```
GIVEN two workspace roots that both hold a marker of the phpactor entry "php"
WHEN mcpls starts and a tool is called on a file of the second root
THEN servers php#1 and php#2 exist and php#2 answers, with the second root as rootUri
```

## Functional Requirements

| ID | Requirement | Priority |
|----|-------------|----------|
| FR-001 | THE SYSTEM SHALL accept `root_uri = "per_root"` on a server entry, and use it by default for a `phpactor` command only | must |
| FR-002 | THE instance roots of an entry SHALL be the workspace roots that hold one of its project markers, in configured order, at most 8; an entry without markers matches every root, and an entry that matches none is not applicable. WHEN more than 8 roots match THE SYSTEM SHALL log one warning | must |
| FR-003 | THE SYSTEM SHALL assign every workspace root to exactly one instance: that of the innermost instance root containing it, else the first | must |
| FR-004 | THE SYSTEM SHALL send each instance its own root as `rootUri` and as the first of `workspaceFolders`, followed by the other roots assigned to it, and SHALL report file changes to it only below those folders | must |
| FR-005 | WHEN an entry runs one instance THE SYSTEM SHALL keep the entry id; WHEN it runs several THE SYSTEM SHALL name them `<id>#1`, `<id>#2` and so on in root order and log each with its root | must |
| FR-006 | THE SYSTEM SHALL apply the allowlist check and the server selection once per entry, and pinning and vetting per instance. WHEN all instances are refused for one cause THE SYSTEM SHALL record one refusal under the entry id. The untrusted-mode boundary stays the full set of workspace roots | must |
| FR-007 | THE SYSTEM SHALL route a file by the table of its innermost workspace root, and a path outside every root to the first instance | must |
| FR-008 | WHEN an instance publishes diagnostics for a file assigned to another instance THE SYSTEM SHALL drop them | must |
| FR-009 | WHEN `workspace_symbol_search` asks the instances of a `per_root` entry that runs several THE SYSTEM SHALL start the dormant ones and respawn the crashed ones, also when other servers are eligible, under one deadline shared by the call and within `max_concurrent_server_starts`. An instance still queued at the deadline reads `not_started`, one still starting reads `initializing`, and that start goes on | must |
| FR-010 | `restart_server` SHALL accept an instance id, or the configured entry id meaning all its instances; the `server` filter of the log and message tools SHALL take running ids only | must |
| FR-011 | `mcpls doctor` and `get_tool_support` SHALL report per instance; `get_tool_support` with a `file_path` reports the route of that file | must |
| FR-012 | THE server-start limit, on-demand start and idle stop ([[lsp/017-on-demand-server-start-and-idle-stop/spec\|lsp/017]]) SHALL apply to each instance separately | must |

## Non-Functional Requirements

- NFR-001: only the markers of `per_root` entries are searched root by root; other entries keep the early stop of the marker scan.
- NFR-002: each instance is a separate process with its own memory.

## Security

> [!warning] Upgrade note
> phpactor runs PHP code of each root it is given. With the `per_root` default it runs that code for every matching root (up to 8) in trusted mode without a config change; v0.11.0 sent no `rootUri`, so phpactor did not start there (#1132). `root_uri = "workspace"` keeps one server.

In untrusted mode `--allow-server` and `--allow-root-uri` take the entry id, and root consent covers every instance of the entry (#1145, [[runtime/003-workspace-supplied-code-execution/spec|runtime/003]]).

## Edge Cases

| Scenario | Expected Behavior |
|----------|-------------------|
| Nested roots, both matching | Each has its own instance; a file goes to the innermost, in either configured order |
| Root without a marker, or the ninth and later matching root | Served by the instance of an enclosing instance root, else by the first |
| One matching root among several | One instance under the entry id, rooted at the matching root, with all roots as folders |
| Some instances of an entry refused | Each refusal is recorded under its instance id; the other instances run and do not take over its files |
| Single-instance `per_root` entry, dormant, other servers eligible for a search | Not started; reads `not_started` as in lsp/017 FR-009 |
| A configured id equals a generated one | The duplicate-id startup error |
| References, rename or call hierarchy of a symbol used in several instance roots | One instance answers, so uses in the other instances' roots are missing without a notice; with nested roots a symbol of the inner root loses its uses in the outer one |

## Success Criteria

- A tool call on a file in any matching root (up to 8) is answered by a server whose `rootUri` is that root.
- Every workspace root is in the `workspaceFolders` of exactly one instance of an entry.
- A workspace symbol search with all instances dormant returns symbols of every root whose instance starts before the deadline.
- An entry with `root_uri = "workspace"` behaves as before.

## Agent Boundaries

- Always: derive routing, folders, watching and publish ownership from the one root assignment.
- Ask first: a different instance limit, or `per_root` as the default for another command.
- Never: narrow the untrusted-mode boundary to an instance's roots.

## See Also

- [[constitution]] — project principles
- [[MOC-specs]] — all specifications
