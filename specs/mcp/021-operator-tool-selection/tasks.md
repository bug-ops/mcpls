---
aliases:
  - "Tool selection tasks"
tags:
  - sdd
  - tasks
  - mcp
  - config
created: 2026-11-29
status: implemented
related:
  - "[[mcp/021-operator-tool-selection/spec]]"
  - "[[mcp/021-operator-tool-selection/plan]]"
---

# Implementation Tasks: Operator tool selection

> [!note] Verification
> Verified locally on macOS; CI on main then passed the Windows tests and the MSRV build (1.99 at the time).

## Progress

- [x] T001: Typed selection in configuration
- [x] T002: Apply the selection to the surface

## T001: Typed selection in configuration

**Spec reference**: [[mcp/021-operator-tool-selection/spec]] FR-001 to FR-003
**Acceptance criteria**:
- [x] Each invalid form fails at startup (tests)
- [x] Public API change listed in `CHANGELOG.md`
**Dependencies**: none
**Files**: `crates/mcpls-core/src/mcp/tool_support.rs`, `config/mod.rs`
**Complexity**: medium

## T002: Apply the selection to the surface

**Spec reference**: [[mcp/021-operator-tool-selection/spec]] FR-004 to FR-006
**Acceptance criteria**:
- [x] Disabled tools absent, rejected and omitted from the report
- [x] Output unchanged without the setting
**Dependencies**: T001
**Files**: `crates/mcpls-core/src/mcp/server.rs`, `tool_support.rs`
**Complexity**: medium

## See Also

- [[mcp/021-operator-tool-selection/spec|spec]]
- [[mcp/021-operator-tool-selection/plan|plan]]
- [[MOC-specs]]
