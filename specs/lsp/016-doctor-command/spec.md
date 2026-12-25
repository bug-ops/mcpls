---
aliases:
  - "Doctor command"
tags:
  - sdd
  - spec
  - lsp
  - cli
created: 2026-11-29
status: implemented
related:
  - "[[constitution]]"
  - "[[lsp/006-server-spawn-install-hint/spec]]"
  - "[[runtime/003-workspace-supplied-code-execution/spec]]"
  - "[[mcp/005-tool-capability-discoverability/spec]]"
---

# Feature: `mcpls doctor`

> [!info] Metadata
> **Type**: enhancement
> **Priority**: P3
> **Issue**: #976

## Overview

There is no way to check a setup without connecting an MCP client. The goal is a subcommand that reports, per configured server, whether it applies, resolves and starts, and which tools it supports. It covers the up-front check left open by [[lsp/006-server-spawn-install-hint/spec|lsp/006]].

Out of scope: installing servers, a human-readable table (output is JSON only), an MCP tool.

## User Story

AS A user setting mcpls up I WANT one command that checks my servers SO THAT failures show up before an agent meets them.

```
GIVEN one applicable server that starts and one whose executable is missing
WHEN mcpls doctor runs
THEN the JSON report names both outcomes and the exit code is non-zero
```

## Functional Requirements

| ID | Requirement | Priority |
|----|-------------|----------|
| FR-001 | `mcpls doctor` SHALL load, validate and plan servers exactly as a normal run does, including `--workspace-trust` and `--allow-server` | must |
| FR-002 | THE report SHALL give per server (for a `per_root` entry, per instance, [[lsp/018-per-root-server-instances/spec\|lsp/018]]): id, applicability (admitted, refused with reason, not applicable), resolved executable, initialize outcome, and tool coverage per language and tool kind as `get_tool_support` computes it | must |
| FR-003 | A refused server SHALL never be started | must |
| FR-004 | Every started server SHALL be shut down before the command returns | must |
| FR-005 | The verdict SHALL be unhealthy, and the exit code non-zero, if and only if an admitted server fails to initialize | must |
| FR-006 | The report SHALL be JSON on stdout; logs stay off stdout | must |
| FR-007 | THE command SHALL drain each started server's notification lanes with a discarding consumer instead of dropping them, so a healthy run prints no drop warnings; configuration warnings from those notifications are still reported | must |

## Non-Functional Requirements

- NFR-001: the command waits until startup has settled every admitted server, as registered or failed. Each `initialize` is bounded by that server's `timeout_seconds` within the start-concurrency limit; there is no wait option and no new default, and no indexing wait.
- NFR-002: server-supplied text in the report passes the existing redaction and bounding.

## Edge Cases

| Scenario | Expected Behavior |
|----------|-------------------|
| No applicable server | Healthy; each server reported as not applicable or refused |
| Server does not initialize within its `timeout_seconds` | Counted as failed to initialize |
| Invalid configuration | The same startup error as a normal run |

## Agent Boundaries

- Always: reuse the startup planning and shutdown of a normal run.
- Ask first: further output formats or checks.
- Never: spawn a refused server or execute anything a normal run would not.

## See Also

- [[constitution]] — project principles
- [[MOC-specs]] — all specifications
- [[lsp/016-doctor-command/plan|plan]] — technical plan
- [[lsp/016-doctor-command/tasks|tasks]] — implementation tasks
