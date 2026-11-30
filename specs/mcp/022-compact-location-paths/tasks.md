---
aliases:
  - "Compact location paths tasks"
tags:
  - sdd
  - tasks
  - mcp
  - payload
created: 2026-11-29
status: implemented
related:
  - "[[mcp/022-compact-location-paths/spec]]"
  - "[[mcp/022-compact-location-paths/plan]]"
---

# Implementation Tasks: Compact location results with relative paths

> [!note] Verification
> Verified locally on macOS; CI on main then passed the Windows tests and the MSRV build (1.99 at the time).

## Progress

- [x] T001: Typed location URI
- [x] T002: Opt-in relative format

## T001: Typed location URI

**Spec reference**: [[mcp/022-compact-location-paths/spec]] NFR-001
**Acceptance criteria**:
- [x] Every construction site produces `Absolute`; output unchanged
**Dependencies**: none
**Files**: `bridge/translator/{dto,navigation,symbols,enclosing}.rs`, `crates/mcpls-bench`
**Complexity**: medium

## T002: Opt-in relative format

**Spec reference**: [[mcp/022-compact-location-paths/spec]] FR-001 to FR-009
**Acceptance criteria**:
- [x] Both formats covered by wire tests
- [x] Breaking change of `Location.uri` listed in `CHANGELOG.md`
**Dependencies**: T001
**Files**: `config/mod.rs`, `mcp/server.rs`, `bridge/translator/dto.rs`
**Complexity**: high

## See Also

- [[mcp/022-compact-location-paths/spec|spec]]
- [[mcp/022-compact-location-paths/plan|plan]]
- [[MOC-specs]]
