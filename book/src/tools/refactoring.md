# Refactoring

In this chapter you learn the tools that propose changes: renames and code actions. They return edits and never write to disk, so the assistant stays in control of what changes and you stay in control of what is approved.

## Prerequisites

- You know how to [address code](overview.md#addressing-code).

## prepare_rename

Checks whether the symbol at a position can be renamed, before you propose a name.

```json
{ "file_path": "/work/app/src/billing.rs", "line": 23, "character": 8 }
```

The result `status` is one of:

| `status` | Meaning |
|----------|---------|
| `renameable` | The rename is valid; the result carries the identifier `range` and, when the server provides it, a `placeholder` |
| `default_behavior` | The server accepts the rename but reports no range |
| `not_renameable` | The position cannot be renamed; the server's reason may appear as `server_message` |

A server that does not support the check is refused with a capability error. A rejection that means "no renameable symbol here" is reported as `not_renameable`, including the `cannot rename` internal error typescript-language-server answers with.

## rename_symbol

Returns the edits that rename a symbol everywhere it is used.

Arguments: `file_path`, `new_name`, and either `line` with `character` or `symbol_name` (with optional `symbol_kind` and `container`).

```json
{
  "file_path": "/work/app/src/data.rs",
  "symbol_name": "process_data",
  "new_name": "handle_data"
}
```

```json
{
  "changes": [
    {
      "uri": "file:///work/app/src/data.rs",
      "edits": [
        {
          "range": {
            "start": { "line": 10, "character": 4 },
            "end": { "line": 10, "character": 16 }
          },
          "new_text": "handle_data"
        }
      ]
    }
  ]
}
```

`changes` is an ordered list: apply its entries in the order given. Most are the text edits of one document (`uri` and `edits`, as above). A server may also ask for file operations, for example the rename of a module file, which appear as entries tagged with `kind`:

| `kind` | Fields |
|--------|--------|
| `create` | `uri`, optional `overwrite`, `ignore_if_exists` |
| `rename` | `old_uri`, `new_uri`, optional `overwrite`, `ignore_if_exists` |
| `delete` | `uri`, optional `recursive`, `ignore_if_not_exists` |

mcpls performs none of them; applying them is up to the caller. A text edit or file operation is dropped (counted in `dropped.out_of_workspace`) if it is outside the workspace or touches a protected path: a workspace root, an ancestor of one, or anything at or below a `.git` entry of a root. Each operation counts as one item toward the result cap.

Check for `dropped` before applying anything. When something was withheld, because it points outside every workspace root or touches a protected path (`out_of_workspace`), names a path the filesystem rejects such as an over-long component (`invalid_path`, counted apart from `out_of_workspace`), uses an edit shape mcpls does not translate, exceeds the per-file cap (`exceeds_item_cap`), or was ignored because the server sent both edit forms and the preferred one does not name its URI (`shadowed`), the result carries a per-reason count:

```json
{ "changes": [], "dropped": { "out_of_workspace": 1 } }
```

A non-empty `dropped` means the rename is incomplete even when `changes` is not empty, and the result must not be applied blindly: text edits can depend on a file operation that was withheld. `dropped` is omitted when nothing was withheld.

mcpls does not return a rename that it can tell may be partial. It waits for the server's load ([how these calls wait](../advanced/lifecycle.md#requests-that-wait-for-the-load-to-settle)) and fails with the retryable "still indexing" error (`-32050`) when no settled answer can be had within the indexing-ready timeout, including while the server keeps reporting progress on a long load and when the second answer is empty but the first was not. A server that has been silent for 60 s counts as no longer loading, and a server that never announces its load is only covered for the first 2 seconds; in both cases an edit can be partial without any sign. This check is also separate from `dropped` above, which reports changes withheld from an otherwise settled rename. If a server reports progress forever and so makes renames fail, set `indexing = "disabled"` on its `[[lsp_servers]]` entry, which turns off these waits and the readiness gate for that server (see [`indexing`](../reference/config.md#indexing)).

An ambiguous `symbol_name` never produces edits; mcpls returns the candidates instead.

Before asking for edits mcpls sends the server every open file that changed on disk. If it cannot, for example because a file became a link out of the workspace, `rename_symbol`, `get_code_actions` and `get_file_rename_edits` fail with the retryable `-32056`, naming one such file.

## get_file_rename_edits

Returns the edits a server wants applied when a file is renamed or moved, such as updated imports. mcpls sends `workspace/willRenameFiles` and writes nothing: it neither applies the edits nor renames the file.

Arguments: `old_path` (an existing file under a workspace root) and `new_path` (under a workspace root; it need not exist).

```json
{ "old_path": "/work/app/src/utils.ts", "new_path": "/work/app/src/helpers/utils.ts" }
```

The result has the shape of `rename_symbol`: `changes` in the order to apply them, and `dropped` when some were withheld, with the same rules. Apply the edits, then rename the file. An empty `changes` means the server has nothing to update.

Only a server that registered for the old file can answer, so an empty result is never returned for another file: a server without `willRename` is refused with the capability error, and one whose filters do not cover `old_path` (rust-analyzer covers Rust sources, not `Cargo.toml`) is refused with an error naming that path. A directory is rejected, as is a `new_path` outside the workspace, on a protected path or containing `..`. Like `rename_symbol`, it does not return edits that it can tell may be partial: it waits for the server's load, asks again when the server was loading while it answered, and fails with the retryable "still indexing" error (`-32050`) when no settled answer can be had. The limits described for `rename_symbol` apply here too.

## get_code_actions

Returns the quick fixes, refactorings and source actions available for a range, with their edits.

Arguments: `file_path`, the four range fields, and optional `kind_filter` (`quickfix`, `refactor`, `source`, or a more specific kind, in any case).

```json
{
  "file_path": "/work/app/src/lib.rs",
  "start_line": 10, "start_character": 5,
  "end_line": 10, "end_character": 15,
  "kind_filter": "quickfix"
}
```

mcpls sends the server up to 64 diagnostics it has published for the file that overlap or touch the range, which servers such as typescript-language-server and clangd need to offer quick fixes. Only the serving server's own diagnostics are sent: those published for the current document version, and those published without a version, which are sent whatever the current version is. mcpls shortens and redacts cached messages, so a fix that a server keys on the full message of such a diagnostic may not be offered.

Use the range of a diagnostic from `get_diagnostics`, or a range from `get_selection_ranges`. The end line must exist in the file. An action's `edit.dropped`, when present and non-empty, means some of its changes were withheld, as for renames. The list is capped; `truncated: true` means some actions, diagnostics or edits were left out.

## What's Next

Continue with [Hierarchies and Navigation](hierarchies.md) to explore how code connects.
