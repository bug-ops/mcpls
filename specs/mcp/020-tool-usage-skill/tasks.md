---
aliases:
  - "Tool usage skill tasks"
tags:
  - sdd
  - tasks
  - mcp
  - skills
created: 2026-11-29
status: implemented
related:
  - "[[mcp/020-tool-usage-skill/spec]]"
  - "[[mcp/020-tool-usage-skill/plan]]"
---

# Implementation Tasks: Tool-usage guidance over the Skills extension

> [!note] Verification
> Verified locally on macOS; CI on main then passed the Windows tests and the MSRV build (1.99 at the time).

## Progress

- [x] T001: Embedded skill text and placeholder rendering
- [x] T002: Serve the skill

## T001: Embedded skill text and placeholder rendering

**Spec reference**: [[mcp/020-tool-usage-skill/spec]] FR-003 to FR-005
**Acceptance criteria**:
- [x] Every placeholder resolves (test)
- [x] Prefix and disabled-tool line applied
**Dependencies**: mcp/021 T001
**Files**: `crates/mcpls-core/src/mcp/skill.md`, `mcp/server.rs`
**Complexity**: medium

## T002: Serve the skill

**Spec reference**: [[mcp/020-tool-usage-skill/spec]] FR-001, FR-002, FR-006, FR-007
**Acceptance criteria**:
- [x] Capability declared; list, get and read work over the wire
- [x] Skill listed once in `resources/list`; subscribing to it is rejected
- [x] Diagnostics resource behavior unchanged
**Dependencies**: T001
**Files**: `crates/mcpls-core/src/mcp/server.rs`
**Complexity**: medium

## See Also

- [[mcp/020-tool-usage-skill/spec|spec]]
- [[mcp/020-tool-usage-skill/plan|plan]]
- [[MOC-specs]]
