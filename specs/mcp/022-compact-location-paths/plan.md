---
aliases:
  - "Compact location paths plan"
tags:
  - sdd
  - plan
  - mcp
  - payload
created: 2026-11-29
status: implemented
related:
  - "[[mcp/022-compact-location-paths/spec]]"
  - "[[constitution]]"
  - "[[mcp/014-tools-list-payload-size/spec]]"
  - "[[bridge/010-workspace-containment-single-predicate/spec]]"
---

# Technical Plan: Compact location results with relative paths

## Approach

`Location.uri` becomes `LocationUri { Absolute(Uri), Relative(String) }` with a string schema and a `Deserialize` implementation (the benchmark probe deserializes results). `LocationsResult` gains `workspace_root`. `LocationsResult::relativize(&WorkspaceRoots)` is the only constructor of `Relative` and is applied in the MCP server layer.

## Testing

Unit tests for relativization (inside, outside, several roots, idempotence); a property test that resolving each entry against `workspace_root` gives the default URI, on Unix and Windows paths including a drive-letter case difference, spaces, `#`, `%`, `:` and non-ASCII characters; wire tests for both formats; golden surface update.

## Contracts

| Item | Preconditions | Postconditions | Undefined behaviour |
|------|---------------|----------------|---------------------|
| `LocationsResult::relativize` | Enrichment already applied; canonical workspace roots | `workspace_root` is set iff a location is owned by the first owning root in configured order; every location that root owns whose URI text meets FR-008 is `Relative` and resolves to the server's URI; all others are unchanged; idempotent | A call before enrichment |

## See Also

- [[mcp/022-compact-location-paths/spec|spec]]
- [[mcp/022-compact-location-paths/tasks|tasks]]
- [[MOC-specs]]
