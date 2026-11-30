---
aliases:
  - "Doctor command tasks"
tags:
  - sdd
  - tasks
  - lsp
  - cli
created: 2026-11-29
status: implemented
related:
  - "[[lsp/016-doctor-command/spec]]"
  - "[[lsp/016-doctor-command/plan]]"
---

# Implementation Tasks: `mcpls doctor`

> [!note] Verification
> Verified locally on macOS; CI on main then passed the Windows tests and the MSRV build (1.99 at the time).

## Progress

- [x] T001: Shared startup assembly and doctor library function
- [x] T002: CLI subcommand, JSON output and user documentation

## T001: Shared startup assembly and doctor library function

**Spec reference**: [[lsp/016-doctor-command/spec]] FR-001 to FR-005
**Acceptance criteria**:
- [x] Normal startup behavior unchanged
- [x] Refused servers never spawned (test)
- [x] Public items documented
**Dependencies**: none
**Files**: `crates/mcpls-core/src/{doctor.rs,lib.rs}`
**Complexity**: high

## T002: CLI subcommand, JSON output and user documentation

**Spec reference**: [[lsp/016-doctor-command/spec]] FR-005, FR-006
**Acceptance criteria**:
- [x] CLI tests pass on all platforms (CI on Linux, macOS and Windows; the tests that run a fake server are Unix only)
- [x] CLI reference updated
**Dependencies**: T001
**Files**: `crates/mcpls-cli/src/{args,main}.rs`, `crates/mcpls-cli/tests/doctor.rs`, `book/src/reference/cli.md`
**Complexity**: medium

## See Also

- [[lsp/016-doctor-command/spec|spec]]
- [[lsp/016-doctor-command/plan|plan]]
- [[MOC-specs]]
