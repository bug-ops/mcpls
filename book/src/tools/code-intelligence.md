# Code Intelligence

In this chapter you learn the tools for reading code: types, definitions, usages, outlines and completions. They answer "what is this, where does it come from, and who uses it". Addressing and result flags are explained in [Tools Overview](overview.md).

## Prerequisites

- You know how to [address code](overview.md#addressing-code).

## get_hover

Returns the type signature and documentation for the symbol at a position.

Arguments: `file_path`, and `line` with `character` or `symbol_name` (with optional `symbol_kind`, `container`).

```json
{ "file_path": "/work/app/src/models.rs", "line": 10, "character": 5 }
```

```json
{
  "contents": "```rust\nstruct User {\n    id: u64,\n    name: String,\n}\n```\n\nUser information structure.",
  "range": {
    "start": { "line": 10, "character": 5 },
    "end": { "line": 10, "character": 9 }
  }
}
```

The result is `null` when the server has no hover information for that position. Hover works best with statically typed languages.

## get_definition

Returns where a symbol is defined, across files and crates.

Arguments: the same addressing as `get_hover`, plus optional `context` (see [enclosing-symbol context](overview.md#enclosing-symbol-context) and [symbol source](overview.md#symbol-source)).

```json
{ "file_path": "/work/app/src/billing.rs", "symbol_name": "process_payment" }
```

```json
[
  {
    "uri": "file:///work/app/src/billing.rs",
    "range": {
      "start": { "line": 23, "character": 0 },
      "end": { "line": 23, "character": 14 }
    },
    "out_of_workspace": false
  }
]
```

A symbol with several definitions returns several locations; an unknown symbol returns an empty array.

## get_references

Finds every usage of a symbol in the workspace.

Arguments: addressing as above, plus `include_declaration` (default `false`) and optional `context`.

```json
{
  "file_path": "/work/app/src/errors.rs",
  "symbol_name": "Timeout",
  "container": "ApiError",
  "context": "enclosing_symbol"
}
```

While the server is loading its project, the call waits, except for a load that started more than 60 seconds earlier and still reports progress. If it cannot get an answer taken outside a load, it returns what it has with `indexing_in_progress: true`: treat that list as possibly incomplete and ask again. A server that was already known to be loading when the call arrived, and stays so past the indexing-ready timeout, gives the retryable "still indexing" error (`-32050`) instead, as does one that keeps rejecting the request during a load. See [how these calls wait](../advanced/lifecycle.md#requests-that-wait-for-the-load-to-settle).

With the TypeScript 7 native server, mcpls keeps imports and re-exports in the list when `include_declaration` is `false` ([details](../advanced/typescript.md#references-without-the-declaration)).

Each location has `uri`, `range`, `out_of_workspace` and, with `context`, the `enclosing_symbol` (and, with `symbol_source`, the `source` of the enclosing symbol). Searching a very common symbol can be slow, and the list is capped (`truncated: true`).

An empty result carries `index_coverage`: `synced_documents` is how many documents are currently synced to the server process (eviction of old documents lowers it), and `server_restarted` is `true` after a restart or respawn and stays `true` for the rest of the session. Some servers index only documents opened in the session, so the empty answer covers only what the server has indexed and is not proof that the symbol is unused. `get_definition` can still resolve such a symbol; touching the files of interest widens the answer.

## get_document_symbols

Returns the outline of one file as a hierarchy of symbols (types, functions, fields) with their ranges.

```json
{ "file_path": "/work/app/src/models.rs" }
```

Symbol names are cut at 256 bytes.

Use it to understand a file before reading it, or to find the exact name for a `symbol_name` argument. Each symbol has a numeric `kind` such as `5` (class or struct), `6` (method), `8` (field), `11` (interface or trait) and `12` (function).

## workspace_symbol_search

Searches symbol names across the whole workspace, with partial and fuzzy matching. It needs no file, so it is the way in when you only know a name.

Arguments: `query` (required, at most 1,000 bytes; a longer one fails with `-32602` naming `query`), `limit` (default 100, capped by the server) and `kind_filter` (a kind name such as `function` or `class`, or the numeric LSP kind).

```json
{ "query": "SessionManager", "kind_filter": "struct" }
```

This tool has no document to route on, so mcpls asks every server that may answer it: each server that claims `workspace_symbols` in `handles`, plus every catch-all server (one that omits `handles`), whatever its language. A server whose `handles` omit the tool is never asked, and neither is one that untrusted-workspace mode refused. With a single such server the result is exactly as described above.

With two or more servers the servers are queried concurrently, each within its own `request_timeout_seconds`, so one slow or dead server never delays or hides the others. The result then also carries:

- `server` on every symbol: the server that produced it.
- `servers`: one entry per asked server, in config order, with an `outcome` of `answered` (and `symbols`, the count it returned before `kind_filter` and `limit`), `initializing`, `unavailable` (failed to start, or its process died; call `restart_server`), `timed_out`, `failed`, `capability_not_advertised`, or `not_started` (an [on-demand server](../advanced/lifecycle.md#start-on-demand-and-stop-when-idle) that is not running; a fanned-out search does not start or restart a server). The instances of a [`per_root`](../reference/config.md#one-server-per-root) entry are the exception, so that a search covers every root: the search starts a dormant one, restarts a crashed one and waits for it, all within one shared deadline. One that is not up in time is `initializing`, or `not_started` if its start had not begun. An `answered` entry with `symbols: 0` carries its own `index_coverage` note, and the top-level `index_coverage` is then omitted. An `answered` entry also carries `indexing_in_progress: true` when that server was still loading its workspace index while it answered, so its list may be incomplete; the field is omitted otherwise. It is a separate signal from `index_coverage`.

A symbol that two servers report identically is kept once, and `kind_filter` and `limit` apply to the merged set (`truncated: true` marks a cut). Before the cut the merged symbols are ranked: an exact name inside the workspace, then other symbols inside the workspace, then an exact name outside it, then the rest. "Exact" means byte-equal to `query`. Within a rank, config order and then each server's own order hold, so a server that answers early cannot reorder the result. Each server contributes at most as many unique symbols as one result can hold (10,000); `truncated: true` is also set when a server had more. With a single server the server's order is kept. If no server answers, the call fails with the most specific error instead of returning an empty list, so an empty `symbols` next to a non-`answered` outcome means "that server could not say", not "no such symbol".

`kind_filtered_out` is the number of symbols `kind_filter` removed; it is omitted when zero. A server may report a newer kind as an older one (a struct as a class), so when the filter removed symbols, search again without it. Symbol and container names are cut at 256 bytes.

When the server itself answers with no symbols, the result carries the same `index_coverage` note as `get_references`. It is not added when `limit` or `kind_filter` emptied a non-empty server answer.

## get_document_highlights

Lists the occurrences of the symbol at a position inside the same file, each marked `read`, `write` or `text`. It is the file-local subset of `get_references` and is faster.

```json
{ "file_path": "/work/app/src/billing.rs", "line": 42, "character": 9 }
```

## get_signature_help

Returns the signatures and parameter documentation for the call at a position, with the active signature and parameter. Position it inside the parentheses of a call.

```json
{ "file_path": "/work/app/src/billing.rs", "line": 57, "character": 31 }
```

Documentation is bounded, see [documentation limits](#documentation-limits). Labels are never cut, because parameter offsets index into them.

## get_completions

Returns completion candidates at a position. Add `trigger` (for example `.`, `:` or `->`) to mimic typing a trigger character.

```json
{ "file_path": "/work/app/src/billing.rs", "line": 57, "character": 18, "trigger": "." }
```

Each item has a `label`, a numeric `kind` (2 method, 3 function, 5 field, 6 variable, 7 class, 9 module), a `detail`, optional `documentation`, `insert_text`, `replace_range` and `additional_edits`. Completion requests are capped at 10 seconds whatever `request_timeout_seconds` says.

- `insert_text` is the text the server would insert, from `textEdit.newText` or `insertText`. It is left out when it equals the label, is a snippet, contains a secret or exceeds 512 bytes. It is never cut.
- `replace_range` is the 1-based range that `insert_text`, or the `label` when `insert_text` is left out, replaces. Replace that range instead of inserting at the cursor, otherwise a typed `.` or prefix can appear twice. It comes from the server's `textEdit` (the `insert` range of an insert-replace edit) and is left out without one, for a snippet, or when the text to insert is withheld.
- `additional_edits` is `true` when the server attaches further edits to the item, such as an added `#include` or import. They are not returned, so apply the completion in an editor-aware tool. The key is left out when `false`.
- For the first five items without documentation, mcpls asks a server that advertises `completionProvider.resolveProvider` for `detail`, `documentation` and additional edits, all within 2 seconds. The result's `unresolved_items` lists the 0-based indexes of items that could have been resolved but were not, because they came after the fifth or the request failed or timed out. For those items a missing `detail`, `documentation` or `additional_edits` means unknown, not none. The list is left out when empty.

At most 100 items are returned, for every server. When a server returns more, mcpls ranks them by how well they match the identifier typed before the cursor (prefix matches first, then subsequence matches, each group ordered by the server's `sortText`, else by label) before cutting, and sets `truncated: true`; type more of the identifier to narrow the list. A server's own `isIncomplete` flag is not reflected in `truncated`.

### Documentation limits

`get_completions` and `get_signature_help` keep at most 512 bytes of each documentation text, and `get_completions` the same for each `detail`; both share 16 KiB per call. A cut text ends with `... (truncated)`. Once the call's budget is spent, later items have no documentation, `detail` or `insert_text` (nor the `replace_range` that goes with it). In both cases the result has `truncated: true`.

## get_inlay_hints

Returns the inferred type and parameter-name annotations an editor would draw inline, for a range.

```json
{
  "file_path": "/work/app/src/billing.rs",
  "start_line": 40, "start_character": 1,
  "end_line": 60, "end_character": 1
}
```

Use it to see inferred types of `let` bindings without hovering over each one.

## What's Next

Continue with [Diagnostics and Formatting](diagnostics.md) to see what the compiler reports.
