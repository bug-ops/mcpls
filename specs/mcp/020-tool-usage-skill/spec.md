---
aliases:
  - "Tool usage skill"
tags:
  - sdd
  - spec
  - mcp
  - skills
created: 2026-11-29
status: implemented
related:
  - "[[constitution]]"
  - "[[mcp/014-tools-list-payload-size/spec]]"
  - "[[mcp/021-operator-tool-selection/spec]]"
---

# Feature: Tool-usage guidance over the Skills extension

> [!info] Metadata
> **Type**: enhancement
> **Priority**: P3
> **Issue**: #980

## Overview

mcpls tells a connected agent nothing about how to combine its tools. The goal is a short usage skill embedded in the binary and served over the MCP Skills extension (`io.modelcontextprotocol/skills`).

Out of scope: skills read from the filesystem, several skills, MCP prompts, and moving any safety or correctness statement out of tool descriptions ([[mcp/014-tools-list-payload-size/spec|mcp/014]] FR-020).

## User Story

AS AN AI coding agent I WANT to load usage guidance on demand SO THAT I use name addressing, positions and incompleteness signals correctly.

```
GIVEN a server with a tool-name prefix
WHEN the client lists and reads the skill
THEN every tool named in it is spelled with the prefix
```

## Functional Requirements

| ID | Requirement | Priority |
|----|-------------|----------|
| FR-001 | THE SYSTEM SHALL declare the skills extension capability, without directory reads, and serve one skill through the extension's list and get methods | must |
| FR-002 | WHEN `resources/read` receives `skill://mcpls-tool-usage/SKILL.md` THE SYSTEM SHALL return the skill text; handling of every other URI is unchanged | must |
| FR-003 | THE skill text SHALL be embedded in the binary and SHALL spell every tool name through the same typed tool name and prefix function as `tools/list` | must |
| FR-004 | THE skill SHALL hold the guidance trimmed from tool descriptions (positions, name addressing, enclosing-symbol notes) | must |
| FR-005 | WHEN tools are disabled ([[mcp/021-operator-tool-selection/spec|mcp/021]]) THE skill SHALL state which, in one generated line | must |
| FR-006 | `resources/list` SHALL contain exactly one `skill://` entry, `skill://mcpls-tool-usage/SKILL.md` with MIME type `text/markdown`, after the diagnostics resources | must |
| FR-007 | Only diagnostics resources SHALL be subscribable: `resources/subscribe` on the skill URI is rejected by the existing path for a non-diagnostics URI with its invalid-params resource URI error, and records no subscription | must |

## Non-Functional Requirements

- NFR-001: no new dependency or Cargo feature.
- NFR-002: the skill does not count towards the `tools/list` budget and stays short.

## Edge Cases

| Scenario | Expected Behavior |
|----------|-------------------|
| Client without the extension | Unaffected; no tool depends on the skill |
| Unknown `skill://` URI | The existing invalid resource URI error, bounded per mcp/017 |

## Known Limitations

- A `skills/get` request whose URI does not name a `SKILL.md` is rejected by the MCP SDK before the mcpls handler runs; the URI it echoes is bounded ahead of it, and only for a body the SDK parses as a `skills/get` request: a body it refuses as malformed (such as one with a duplicate `method`, `id` or `uri`) passes unchanged and keeps its original error (#1050) ([[mcp/017-bounded-client-string-echoes/spec|mcp/017]] FR-019, FR-020, #1033).

## Agent Boundaries

- Always: write a tool name only as a placeholder.
- Ask first: further skills or prompts.
- Never: make the skill the only home of a safety statement.

## See Also

- [[constitution]] — project principles
- [[MOC-specs]] — all specifications
- [[mcp/020-tool-usage-skill/plan|plan]] — technical plan
- [[mcp/020-tool-usage-skill/tasks|tasks]] — implementation tasks
