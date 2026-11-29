---
aliases:
  - "Doctor command plan"
tags:
  - sdd
  - plan
  - lsp
  - cli
created: 2026-11-29
status: implemented
related:
  - "[[lsp/016-doctor-command/spec]]"
  - "[[constitution]]"
  - "[[lsp/006-server-spawn-install-hint/spec]]"
  - "[[runtime/003-workspace-supplied-code-execution/spec]]"
  - "[[mcp/005-tool-capability-discoverability/spec]]"
---

# Technical Plan: `mcpls doctor`

## Approach

A new `mcpls-core` module `doctor` with `pub async fn doctor(config: ServerConfig) -> Result<DoctorReport, Error>`; the report types use closed enums for applicability and verdict. The validate, plan and router-build block of `serve_with` becomes a shared function. The CLI gains an optional subcommand.

## Testing

CLI tests with fake servers (`.exe` names on Windows): healthy, missing executable, refused server never started, exit codes.

## Contracts

| Item | Preconditions | Postconditions | Undefined behaviour |
|------|---------------|----------------|---------------------|
| `mcpls_core::doctor` | Configuration validated by the same path as `serve` | Returns after the last admitted server settles, bounded by the per-server handshake timeouts across start batches; no refused server spawned; every spawned server shut down before return; unhealthy iff an admitted server failed to initialize | none |

## See Also

- [[lsp/016-doctor-command/spec|spec]]
- [[lsp/016-doctor-command/tasks|tasks]]
- [[MOC-specs]]
