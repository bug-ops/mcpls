---
aliases:
  - "Tool usage skill plan"
tags:
  - sdd
  - plan
  - mcp
  - skills
created: 2026-11-29
status: implemented
related:
  - "[[mcp/020-tool-usage-skill/spec]]"
  - "[[constitution]]"
  - "[[mcp/014-tools-list-payload-size/spec]]"
  - "[[mcp/021-operator-tool-selection/spec]]"
---

# Technical Plan: Tool-usage guidance over the Skills extension

## Approach

An embedded `mcp/skill.md` (`include_str!`) with `{{tool}}` placeholders, resolved through `McpTool` and `prefixed_tool_name`. The skill model types and capability builder come from the MCP SDK already in use.

## Testing

A test resolves every placeholder; wire tests cover capability, list, get, read, the `resources/list` entry and the rejected subscription, with and without a prefix and a tool selection.

## Contracts

| Item | Preconditions | Postconditions | Undefined behaviour |
|------|---------------|----------------|---------------------|
| Skill rendering | Configured prefix and tool selection | No unresolved placeholder; the same text from the get method and `resources/read` | none |
| `resources/list` | none | Exactly one `skill://` entry, after the diagnostics resources | none |
| `resources/subscribe` on a `skill://` URI | none | Invalid-params error; no subscription recorded | none |

## See Also

- [[mcp/020-tool-usage-skill/spec|spec]]
- [[mcp/020-tool-usage-skill/tasks|tasks]]
- [[MOC-specs]]
