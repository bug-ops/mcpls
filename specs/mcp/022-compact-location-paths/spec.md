---
aliases:
  - "Compact location paths"
tags:
  - sdd
  - spec
  - mcp
  - payload
created: 2026-11-29
status: implemented
related:
  - "[[constitution]]"
  - "[[mcp/014-tools-list-payload-size/spec]]"
  - "[[bridge/010-workspace-containment-single-predicate/spec]]"
---

# Feature: Compact location results with relative paths

> [!info] Metadata
> **Type**: enhancement
> **Priority**: P3
> **Issue**: #977

## Overview

Location results repeat the absolute `file` URI in every entry. The goal is an opt-in plain-JSON form that states the workspace root once.

Out of scope: any change to the default output, other encodings, workspace symbol and hierarchy results.

## User Story

AS AN agent operator I WANT in-workspace locations given relative to the root SO THAT less context is spent on path prefixes.

```
GIVEN [mcp] location_format = "relative"
WHEN get_references returns two files inside the workspace and one outside
THEN the inside entries are relative, workspace_root is present once, and the outside entry keeps its URI
```

## Functional Requirements

| ID | Requirement | Priority |
|----|-------------|----------|
| FR-001 | THE `[mcp] location_format` setting SHALL accept `uri` (default) and `relative` | must |
| FR-002 | WHEN `relative`, the results of `get_definition`, `get_references`, `go_to_implementation`, `go_to_type_definition` and `go_to_declaration` SHALL give each location owned by the stated root as a relative reference and SHALL state `workspace_root` | must |
| FR-003 | `workspace_root` SHALL be present only when at least one location is relative; other locations keep absolute URIs | must |
| FR-004 | Relativization SHALL use the shared containment predicate and SHALL run after enclosing-symbol enrichment, so it changes no lookup | must |
| FR-005 | WHEN `uri`, the output SHALL be unchanged | must |
| FR-006 | Each location SHALL be assigned to the first canonical root, in configured order, that contains it. `workspace_root` SHALL be the first root in configured order that owns at least one location of the result, and only locations it owns become relative, whatever the order of the server's answer. Locations under other roots, out-of-workspace locations and URIs that cannot be split under a root stay absolute | must |
| FR-007 | `workspace_root` SHALL be the `file` URI of the canonical root with a trailing `/` | must |
| FR-008 | A relative entry SHALL be the server's URI text after the `workspace_root` prefix, byte for byte; mcpls does not decode or re-encode it. A URI that does not start with the root's spelling (`Url::from_directory_path` of the canonical root), or whose remainder would begin with a segment containing `:`, stays absolute. Resolving an entry against `workspace_root` yields the server's URI exactly. | must |
| FR-009 | The schema SHALL describe `uri` as possibly relative (the shared `Location` definition, at most 24 B) and `workspace_root` as the root of the relative `uri` entries, absent when every `uri` is absolute. Together they state the resolution rule; no longer per-field text is required (mcp/014 budget). The schema type of `uri` stays a string. | must |

## Non-Functional Requirements

- NFR-001: the location path is a typed absolute-or-relative value; the published schema stays a string.
- NFR-002: schema growth stays within [[mcp/014-tools-list-payload-size/spec|mcp/014]] FR-021.

## Edge Cases

| Scenario | Expected Behavior |
|----------|-------------------|
| No location under any root | Output identical to the default, no `workspace_root` |
| Locations under two roots | The first configured owning root is stated; the other root's locations stay absolute |
| Remainder after the root begins with a segment containing `:` | The location stays absolute |
| Server spells the root differently (for example a percent-encoded `@` or drive letter) | The location stays absolute |
| Relativization applied twice | Same result |
| Non-`file` URI | Kept as is |

## Known Limitations

- A result with a single location is slightly larger in relative form, because the root is stated once beside it.
- Relativization cost on very large results is not optimized (#1032).
- Windows behavior, including how servers spell a drive letter, was not run.

## Agent Boundaries

- Always: build relative values in one place.
- Ask first: extending the form to other tools.
- Never: change the default output.

## See Also

- [[constitution]] — project principles
- [[MOC-specs]] — all specifications
- [[mcp/022-compact-location-paths/plan|plan]] — technical plan
- [[mcp/022-compact-location-paths/tasks|tasks]] — implementation tasks
