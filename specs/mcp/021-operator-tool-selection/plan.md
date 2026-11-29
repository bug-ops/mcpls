---
aliases:
  - "Tool selection plan"
tags:
  - sdd
  - plan
  - mcp
  - config
created: 2026-11-29
status: implemented
related:
  - "[[mcp/021-operator-tool-selection/spec]]"
  - "[[constitution]]"
  - "[[mcp/014-tools-list-payload-size/spec]]"
  - "[[mcp/005-tool-capability-discoverability/spec]]"
---

# Technical Plan: Operator tool selection

## Approach

`McpTool` becomes public and `#[non_exhaustive]`, with a hand-written `Deserialize` looking names up in `McpTool::ALL` by `spec().name`. `ToolSelection { Enabled(EnabledTools), Disabled(DisabledTools) }` (two set types, so each keeps its own invariant) is parsed through `try_from` a raw table. `build_tool_router` retains the selected tools before applying the prefix; the support report skips the others.

## Testing

Configuration cases for each rejection; router, support report and instructions tests; one wire test calling a disabled tool.

## Contracts

| Item | Preconditions | Postconditions | Undefined behaviour |
|------|---------------|----------------|---------------------|
| `ToolSelection` deserialization | A `tools` table | `Enabled` is non-empty and `Disabled` is not the full set; otherwise an error | none |
| `McpTool` deserialization | A string | The tool of that unprefixed name, or an error | none |

## See Also

- [[mcp/021-operator-tool-selection/spec|spec]]
- [[mcp/021-operator-tool-selection/tasks|tasks]]
- [[MOC-specs]]
