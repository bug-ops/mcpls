# Tools Overview

In this chapter you learn the conventions every mcpls tool shares: how code is addressed, what the advisory flags in results mean, and how to read errors. The next chapters then cover the 33 tools by task. Learn these rules once and every tool becomes predictable.

## Prerequisites

- A [connected client](../getting-started/connect-client.md).

## The 33 tools at a glance

| Task | Tools |
|------|-------|
| [Read and navigate code](code-intelligence.md) | `get_hover`, `get_definition`, `get_references`, `get_completions`, `get_document_symbols`, `workspace_symbol_search`, `get_document_highlights`, `get_signature_help`, `get_inlay_hints` |
| [Diagnostics and formatting](diagnostics.md) | `get_diagnostics`, `get_cached_diagnostics`, `get_workspace_diagnostics`, `format_document`, `format_range`, `get_folding_ranges`, `get_selection_ranges` |
| [Refactor](refactoring.md) | `prepare_rename`, `rename_symbol`, `get_file_rename_edits`, `get_code_actions` |
| [Hierarchies and navigation](hierarchies.md) | `go_to_implementation`, `go_to_type_definition`, `go_to_declaration`, `prepare_call_hierarchy`, `get_incoming_calls`, `get_outgoing_calls`, `prepare_type_hierarchy`, `get_supertypes`, `get_subtypes` |
| [Monitor and control servers](server-control.md) | `get_server_logs`, `get_server_messages`, `get_tool_support`, `restart_server` |

Every tool is read-only except `restart_server`, which stops and starts language server processes. Tools that produce edits (`rename_symbol`, `get_file_rename_edits`, `format_document`, `format_range`, `get_code_actions`) return them without applying them.

If you set `mcp.tool_prefix`, every name above gains the prefix, as in `{tool_prefix}_get_hover`.

An operator can offer only some of these tools with [`mcp.tools`](../reference/config.md#tools).

### The tool-usage skill

You do not have to teach your assistant the conventions in this chapter by hand: mcpls ships them as a skill named `mcpls-tool-usage`. It covers positions, name addressing, enclosing symbols, the incompleteness signals, diagnostics and applying edits, spells tool names with your prefix and names the disabled tools.

How a client gets it:

- with the MCP Skills extension, through `skills/list` and `skills/get`;
- without it, by reading the resource `skill://mcpls-tool-usage/SKILL.md`, the last entry of `resources/list`.

Whether the assistant loads it automatically depends on the client. The resource cannot be subscribed to.

## Addressing code

Most tools take a `file_path`, which must be an absolute path to a file under a workspace root.

Position-based tools use two integers:

- `line`: the line number, starting at 1.
- `character`: the column, starting at 1, counted in UTF-16 code units. For ASCII text this is the character count. See [Positions and Encodings](../advanced/positions.md) for the rest.

Range tools take `start_line`, `start_character`, `end_line` and `end_character` the same way. The end line must exist in the file.

Positions are 1-based everywhere, so `0` is invalid. A flat `line` or `character` of `0`, or above 1,000,000, is rejected with `-32602` before any server is asked. Inside a nested object, such as the `range` of a call or type hierarchy `item` you pass back, a `0` fails deserialization instead and the error text comes from the parser, not from mcpls.

### Addressing a symbol by name

`get_hover`, `get_definition`, `get_references`, `go_to_implementation`, `go_to_type_definition`, `prepare_call_hierarchy` and `rename_symbol` accept a symbol name instead of a position:

| Parameter | Meaning |
|-----------|---------|
| `symbol_name` | A symbol defined in the file; may be qualified, such as `Type::method` or `Type.method` |
| `symbol_kind` | Optional filter by kind (`function`, `method`, `struct`, ...) or numeric LSP `SymbolKind` |
| `container` | Optional filter: only symbols directly inside a type, impl, class or module of this name |

Give exactly one form. A request with both, neither, or half a position is rejected with `-32602`.

```json
{
  "file_path": "/work/app/src/parser.rs",
  "symbol_name": "Parser::parse",
  "symbol_kind": "method"
}
```

The result carries `resolved_symbol` with the `name`, `kind`, `container`, the position that was queried and `position_source` (`selection_range` or `inferred`). The `name` and `container` in `resolved_symbol` and in ambiguity candidates are cut at 256 bytes; matching and the `container` filter read the full names. mcpls never guesses. A name that matches several symbols, none, or whose identifier cannot be located fails with `-32602` and a structured `data.resolution`:

| `resolution` | Meaning |
|--------------|---------|
| `ambiguous` | Several symbols match; every candidate is listed with its position |
| `not_found` | No symbol has that name |
| `not_defined_in_file` | No document symbol has that name, but it occurs in the file's text (it may be a local variable, a parameter, a reference or an import); address it by line and character |
| `position_unverified` | The identifier could not be located unambiguously, or lies beyond the 16 MiB of text one call examines |

`rename_symbol` never produces edits for an ambiguous name. `get_signature_help` and `get_completions` take a position only.

## Reading results

### Truncation

List-returning tools are capped at a fixed maximum. When more exist, the result has `truncated: true`.

### Advisory flags

Two flags never block or filter a result; they tell the assistant when to be careful.

- **`out_of_workspace`** is set on each location that falls outside every workspace root, such as the standard library or a dependency. The location is valid; it is simply not under your roots.
- **`positions_degraded`** appears when a column could not be converted exactly for a server that does not use UTF-16. `"request"` means the position you sent reached the server unconverted, so the result may describe a different symbol and should not be trusted. `"response"` means only returned `character` offsets may be inexact. The flag is omitted when everything converted exactly.

### Indexing and diagnostics flags

Results that depend on the server's index carry `indexing_in_progress`. `true` means an empty or partial answer may be incomplete: ask again later.

For most tools it says that the server was indexing during the call. For `get_references` and the hierarchy walks it says that mcpls could not get an answer it can vouch for, see [how these calls wait](../advanced/lifecycle.md#requests-that-wait-for-the-load-to-settle).

### Relative location URIs

With [`mcp.location_format = "relative"`](../reference/config.md#location_format), the results of `get_definition`, `get_references`, `go_to_implementation`, `go_to_type_definition` and `go_to_declaration` state one workspace root once, in `workspace_root`, and give the `uri` of each location under it as a reference relative to that root:

```json
{
  "workspace_root": "file:///work/app/",
  "locations": [
    { "uri": "src/parser.rs", "range": { "start": { "line": 16, "character": 5 }, "end": { "line": 16, "character": 9 } } },
    { "uri": "file:///home/me/.cargo/registry/src/serde/lib.rs", "range": { "start": { "line": 3, "character": 1 }, "end": { "line": 3, "character": 6 } }, "out_of_workspace": true }
  ]
}
```

Resolve each relative `uri` against `workspace_root` to get exactly the URI the server sent. An entry that is already absolute resolves to itself, so one rule covers both.

A location keeps its absolute URI when:

- it is outside the workspace, or under a different root (with several roots, one is chosen: the first configured one that can shorten something);
- the relative form would not resolve back exactly, for example with a `:` in its first path segment, or a `?` or `#`;
- the server spells the root differently from mcpls, for example with a percent-encoded `@` or drive letter.

`workspace_root` is absent when nothing was shortened. All other tools, including `workspace_symbol_search` and the hierarchies, always return absolute URIs.

### Enclosing-symbol context

`get_references`, `get_definition`, `go_to_implementation`, `go_to_type_definition`, `go_to_declaration` and `get_diagnostics` accept `context`: `"none"` (the default, no extra work) or `"enclosing_symbol"`. With the second value, each location or diagnostic gains an `enclosing_symbol` naming the innermost symbol that contains it. The five location tools also accept `"symbol_source"`, which adds the symbol's source text (see [symbol source](#symbol-source)); `get_diagnostics` accepts only the first two values.

```json
{
  "uri": "file:///work/app/src/parser.rs",
  "range": { "start": { "line": 15, "character": 4 }, "end": { "line": 15, "character": 8 } },
  "enclosing_symbol": {
    "status": "resolved",
    "name_path": ["Parser", "parse"],
    "kind": 6,
    "range": { "start": { "line": 12, "character": 1 }, "end": { "line": 30, "character": 2 } },
    "fidelity": "hierarchical"
  }
}
```

| `status` | Meaning |
|----------|---------|
| `resolved` | The innermost containing symbol, with `name_path` (outermost first), LSP numeric `kind`, `range` and `fidelity` |
| `top_level` | The file's symbols were read and none contains the item |
| `not_computed` | Skipped, with a `reason`: `file_cap`, `out_of_workspace`, `tracker_limit` or `deadline` (the time budget or the per-call lookup budget ran out) |
| `unavailable` | Attempted and failed, with a `reason`: `capability_absent`, `request_failed` or `timed_out` |

`not_computed` and `unavailable` mean nothing is known; never read them as top level. The lookup costs one `documentSymbol` request per distinct file, capped at 16 files (or `max_documents / 4` when `workspace.max_documents` is below 64) and a 30 second budget. An `enrichment` object reports `files_enriched`, `files_skipped` and `cut_short`. Names in `name_path` are cut at 256 bytes, and `name_path` holds at most 8 segments: a deeper path keeps the outermost name, a `…` segment and the 6 innermost names. One call returns at most 1 MiB of `name_path` text; later items carry only the innermost name. When that budget is spent and a later path loses segments, `enrichment.cut_short` is `true`; a one-segment `name_path` then does not mean the symbol is top-level. The primary result is never affected.

### Symbol source

With `context: "symbol_source"`, each location from `get_references`, `get_definition`, `go_to_implementation`, `go_to_type_definition` and `go_to_declaration` carries the enclosing-symbol lookup above plus a `source` taken from the document text mcpls already tracks, so it adds no request; the text comes from that tracked document, and converting a position may read a line from disk, as for any location:

| `source.status` | Meaning |
|-----------------|---------|
| `included` | `text` of the symbol, lines joined with `\n`, with `truncated: true` when it was cut at 200 lines or 16 KiB |
| `same_as` | The span equals that of the earlier item `item` (an index into `locations`), which carries the text; 30 references inside one function cost one copy |
| `not_computed` | No text, with a `reason`: `no_span`, `call_budget`, `document_changed` or `symbol_lookup_skipped` |

For `get_references` the span is the symbol the reference sits in; a top-level reference has `no_span`. For the go-to tools it is the symbol the location names, else the `targetRange` of the server's link answer (local variables and parameters), else `no_span`. One call returns at most 64 KiB of `included` text, cuts at most 256 distinct spans and examines at most 16 MiB of document text, so many cuts in very long lines cannot stall a worker. An item that does not fit any of these budgets is `call_budget` (later, smaller ones can still fit). `document_changed` means the document changed after the symbol lookup, so the ranges no longer describe its text. `symbol_lookup_skipped` means the file's symbol lookup was skipped or failed; the item's `enclosing_symbol` says why. The text is server-influenced content, passed through verbatim.

### Key naming

Keys that mcpls defines are `snake_case`. Objects passed through from the language server keep LSP's casing, such as the `Diagnostic` items and `selectionRange` on call hierarchy items.

### Arguments

A tool's `outputSchema` lists a field as `required` when mcpls always serializes it, even when its value can be `null`, so a schema-validating client can rely on the key being present.

A tool accepts only the arguments its schema declares. An argument name the tool does not declare, such as `kinds` instead of `kind_filter`, is rejected with an error that names the first unknown field and lists the accepted ones, instead of being ignored. Every `tools/list` input schema carries `additionalProperties: false`, so a schema-validating client sees the same rule. The `data` field of a call or type hierarchy item stays open, because it is opaque by contract.

Kind filters (`kind_filter` of `workspace_symbol_search` and `get_code_actions`, `symbol_kind` of the symbol-addressed tools, `kind` of `get_folding_ranges`) accept their names in any case, and an unknown or over-long value is rejected as `-32602` with the valid values.

## Errors

Failures are returned as MCP errors with a code and a message, except malformed arguments, which come back as a tool result with `isError: true`. Common ones:

| Situation | What to do |
|-----------|-----------|
| No server for the file's language | Add an `[[lsp_servers]]` entry, or install the server |
| `-32602` invalid params | Fix the path or parameters; a path outside every root is rejected, and so is a text argument that is blank or too long (`new_name` or `query` above 1,000 bytes, `symbol_name` above 256 bytes, `trigger` above 8 bytes). The message names the offending field, for example `` `query` `` |
| Tool result with `isError: true` and `failed to deserialize parameters: ...` (unknown field, wrong type, `null` for a defaulted argument) | Use only the arguments the tool declares, with the declared types; the message names the field and lists the accepted ones |
| Server still starting (`ServerInitializing`, `-32051`, retryable) | Wait and retry |
| Server still indexing (`-32050`, retryable) | Wait and retry, or raise `workspace.indexing_ready_timeout_seconds` |
| Server restarted while a request was in flight (`-32054`, retryable) | Retry the request |
| On-demand server not running (`ServerNotStarted`, `-32055`, retryable) | Call `get_diagnostics` or another tool on one of its files, which starts it, then retry |
| A file changed on disk that the server could not be told about (`-32056`, retryable), from a tool that returns edits | Retry; if it persists, `restart_server` |
| `capability_not_advertised` | The server lacks the feature; see `get_tool_support` |

A path, resource URI or method name that you send and that appears in an error message is escaped and shortened, so control characters and very long input never reach the log or your terminal unchanged.

See [Troubleshooting](../guide/troubleshooting.md) for the fixes.

## What's Next

Start with [Code Intelligence](code-intelligence.md), the tools you will use most.
