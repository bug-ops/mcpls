---
aliases:
  - "Tool selection"
tags:
  - sdd
  - spec
  - mcp
  - config
created: 2026-11-29
status: implemented
related:
  - "[[constitution]]"
  - "[[mcp/014-tools-list-payload-size/spec]]"
  - "[[mcp/005-tool-capability-discoverability/spec]]"
---

# Feature: Operator tool selection

> [!info] Metadata
> **Type**: enhancement
> **Priority**: P3
> **Issue**: #995

## Overview

An operator cannot restrict which tools mcpls exposes. The goal is a static, per-process selection in configuration.

Out of scope: categories, presets, read-only modes, per-session or capability-driven filtering.

## User Story

AS AN operator I WANT to enable or disable tools by name SO THAT a deployment pays for and permits only what it needs.

```
GIVEN [mcp] tools = { disabled = ["restart_server"] }
WHEN the client lists tools, calls restart_server and calls get_tool_support
THEN restart_server is absent, the call is rejected as an unknown tool, and the report omits it
```

## Functional Requirements

| ID | Requirement | Priority |
|----|-------------|----------|
| FR-001 | THE `[mcp] tools` setting SHALL accept exactly one of `enabled = [...]` or `disabled = [...]`; absent means every tool | must |
| FR-002 | Names SHALL be the unprefixed tool names, parsed into the typed tool enum from the single table of tool specs; an unknown or prefixed name is a startup error | must |
| FR-003 | An empty `enabled`, a `disabled` that covers every tool, or both keys SHALL be a startup error | must |
| FR-004 | A disabled tool SHALL be absent from `tools/list`, rejected on call, and omitted from `get_tool_support` | must |
| FR-005 | WHEN `get_tool_support` is disabled THE server instructions SHALL NOT point to it | must |
| FR-006 | The selection SHALL be fixed for the process lifetime | must |

## Non-Functional Requirements

- NFR-001: an invalid or empty selection is unrepresentable after configuration parsing.
- NFR-002: with no setting, output is unchanged.

## Edge Cases

| Scenario | Expected Behavior |
|----------|-------------------|
| `disabled = []` | Every tool is exposed |
| Duplicate names | Same as listing the name once |
| Tool-name prefix set | The selection uses unprefixed names; filtering happens before prefixing |

## Known Limitations

- The selection restricts tools only; it is not access control for `resources/read` or `resources/subscribe`.
- Tool descriptions, the usage skill, the default instructions and the tool-error hints name only exposed tools, under the configured prefix (#1036). A custom `[mcp].instructions` text is sent verbatim, server-originated text such as LSP messages is not rewritten, and the error hint is rewritten only for a top-level `SymbolResolution` or `ServerNotStarted` error, not one nested in another error's source chain.

## Agent Boundaries

- Always: derive names from the tool table.
- Ask first: grouping or preset syntax.
- Never: add an environment variable, or keep a disabled tool callable.

## See Also

- [[constitution]] — project principles
- [[MOC-specs]] — all specifications
- [[mcp/021-operator-tool-selection/plan|plan]] — technical plan
- [[mcp/021-operator-tool-selection/tasks|tasks]] — implementation tasks
