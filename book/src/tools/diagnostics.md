# Diagnostics and Formatting

In this chapter you learn how to read the errors and warnings a language server reports, and how to ask for formatting and structural ranges. Diagnostics are what turn an assistant's "this should compile" into a checked fact.

## Prerequisites

- You know how to [address code](overview.md#addressing-code).

## get_diagnostics

Returns the errors, warnings and hints for one file, merged from a fresh pull request and the notifications the server has pushed (for example clippy results from rust-analyzer).

```json
{ "file_path": "/work/app/src/main.rs" }
```

```json
{
  "diagnostics": [
    {
      "range": {
        "start": { "line": 10, "character": 8 },
        "end": { "line": 10, "character": 24 }
      },
      "severity": "error",
      "message": "cannot find value `undefined_variable` in this scope",
      "code": "E0425"
    }
  ],
  "availability": "published",
  "origin": "pull",
  "indexing_in_progress": false,
  "push_notifications_degraded": false
}
```

Severity is `error`, `warning`, `information` or `hint`. Add `context: "enclosing_symbol"` to see which function each diagnostic is in.

A diagnostic also carries these fields when the server provides them. `get_diagnostics`, `get_cached_diagnostics` and `get_code_actions` use the same shape:

| Field | Meaning |
|-------|---------|
| `source` | What reported it, such as `ts` or `clippy`; cut at 128 bytes |
| `tags` | `unnecessary` (unused or unreachable code) and `deprecated`; other tag values are dropped |
| `code_description_href` | Web page documenting `code`; only `http` and `https` links of reasonable length are passed on |
| `related_information` | At most 8 entries, each a `location` (marked `out_of_workspace` like a navigation result) and a `message` cut at 1024 bytes |

Read the extra fields before you trust an empty list:

| Field | Values and meaning |
|-------|--------------------|
| `availability` | `published`: the server reported on the file, so an empty list means clean. `pending`: nothing was published yet. `evicted`: a publish was lost, either dropped to bound the cache or unreadable (oversized, malformed or undecodable). An empty list next to `pending` or `evicted` is not a clean file |
| `origin` | `pull` when a `textDocument/diagnostic` request answered, `push_cache` when the server has no pull support and the cache alone answered, `cache_after_failed_pull` when the pull failed and the cache answered |
| `indexing_in_progress` | `true` if the server was still indexing during the read, so early errors may be false and real ones may be missing |
| `push_notifications_degraded` | `true` if the server crashed and restarted during this session, so push-only diagnostics may be missing until mcpls restarts |

**Hints about unused and deprecated code.** Because mcpls declares tag support, some servers publish hints they would otherwise hold back: pyright reports "is not accessed" and unreachable code with severity `hint` and the tag `unnecessary`, and deprecated uses with `deprecated`. These count against the limit on cached diagnostics. To see only problems, filter on `severity`; `tags` tells the hints apart.

**After an edit.** Once mcpls has re-synced a changed file, a pushed diagnostic from an older version of the file is not listed when the server's pull for the current version no longer reports it, so an error you just fixed does not linger for the 250 to 350 ms a server such as pyright needs to publish again. Only items the same server's pull reported before are dropped: pushed diagnostics that no pull ever reports (clippy results from rust-analyzer, for example) stay. If the pull failed or the server answers only by push, nothing is dropped and the latest push is the answer. Limits: a pushed item without a `source` that no earlier pull covered, and items of a server whose pulls never reported that `source` yet (for example its first pull came back empty), stay until the server publishes again.

Diagnostics from the two sources are deduplicated by severity, code and proximity (within 3 lines), without comparing messages. Two distinct errors with the same code that start within 3 lines appear once, with the pulled message.

## get_cached_diagnostics

Returns what mcpls already holds for a file, with no new analysis: the diagnostics the server pushed plus the last full report a `get_diagnostics` call stored. It is fast and takes only `file_path`.

While the file's server is still starting it returns the retryable `ServerInitializing` error, and if the server failed to start it returns that failure, instead of an empty list. For a server that [starts on demand](../advanced/lifecycle.md#start-on-demand-and-stop-when-idle) and is not running, it returns the retryable `ServerNotStarted` error (`-32055`) and does not start it; `get_diagnostics` does. An empty list therefore always means "no diagnostics". The same cache backs the `lsp-diagnostics://` resource; see [Diagnostics and Resources](../advanced/diagnostics.md).

## get_workspace_diagnostics

Counts the diagnostics mcpls holds for the whole workspace, so an assistant can see which files have problems without asking about each one. It reads the same cache as `get_cached_diagnostics`, sends no request and starts no server. Before reading, it sends each running server the open documents that changed on disk, waiting at most 2 seconds.

For those documents it also sends `textDocument/didSave` to servers that advertise it, which starts their on-save checks, such as rust-analyzer's `cargo check` with the workspace's build scripts and procedural macros. The call does not wait for the results, so call again to read them. A hover or go-to request made while the checks run may wait for them, or fail with `-32050`. In an [untrusted workspace](../advanced/untrusted-mode.md) mcpls sends no `didSave`.

Arguments, both optional: `min_severity` (`error`, `warning`, `information` or `hint`, the default, which counts everything) and `limit` (default 50, at most 200 files).

```json
{ "min_severity": "warning" }
```

```json
{
  "files": [
    { "file_path": "/work/app/src/parser.rs", "error": 2, "warning": 1, "information": 0, "hint": 0 },
    { "file_path": "/work/app/src/billing.rs", "error": 0, "warning": 3, "information": 0, "hint": 0 }
  ],
  "totals": { "error": 2, "warning": 4, "information": 0, "hint": 0 },
  "total_files": 2,
  "truncated": false
}
```

Files with the most errors come first, then by path. `totals` and `total_files` cover every matching file, and `truncated: true` means some are not listed. The counts for a file are those of `get_cached_diagnostics`, which also gives the messages. Only published diagnostics are covered, so a file that is missing is not proven clean: the server may not have analyzed it. A file written after its report arrived, or removed since, carries `stale: true`: its counts may be out of date. A file mcpls has open is marked only when its content changed. The mark goes away once the server publishes the file again, so ask again shortly. Some servers publish only when the diagnostics change, as rust-analyzer does with `checkOnSave = false`: after an edit that changes none, the mark stays. `get_diagnostics` does not replace published reports: `cargo check` errors in its answer can describe the old content until the server is sent `didSave`, for example by `get_workspace_diagnostics`. The mark stays while an older published report is counted. `evicted: true` means the cache dropped diagnostics to make room.

## format_document

Returns the text edits that format a whole file.

Arguments: `file_path`, and optional `tab_size` (1 to 32) and `insert_spaces`.

```json
{ "file_path": "/work/app/src/main.rs" }
```

An omitted option is inferred from the file, each one on its own: mostly tab-indented lines mean tabs, otherwise the most common indent step of 2, 3, 4 or 8 spaces gives the width. Only the first 500 lines, up to 64 KiB, are read. When nothing can be inferred the defaults are 4 and `true`. An option you pass is always used as given.

The edits are returned, not applied.

## format_range

Returns the edits that format only a range. Arguments: `file_path`, the four range fields, and optional `tab_size` and `insert_spaces`, inferred as for `format_document`. A line past the end of the file is rejected.

```json
{
  "file_path": "/work/app/src/main.rs",
  "start_line": 12, "start_character": 1,
  "end_line": 20, "end_character": 1
}
```

Not every server supports range formatting; rust-analyzer does not advertise it.

## get_selection_ranges

Returns the ranges that enclose a position, innermost first (expression, statement, block, function, and so on). Pass one of them to `get_code_actions` or `format_range`.

```json
{ "file_path": "/work/app/src/main.rs", "line": 14, "character": 9 }
```

## get_folding_ranges

Returns the foldable regions of a file with 1-based lines, a `kind` and collapsed text, sorted by start line with the longest first. Argument `kind` is `all` (default), `comment`, `imports` or `region`, in any case.

```json
{ "file_path": "/work/app/src/lib.rs", "kind": "imports" }
```

It is a compact way to see the shape of a large file.

## What's Next

Continue with [Refactoring](refactoring.md) to turn what you found into changes.
