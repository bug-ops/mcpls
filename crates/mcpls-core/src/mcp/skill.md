# Using the mcpls tools

mcpls answers from language servers. Every tool is a read-only query except `{{restart_server}}`: edits are returned to you, never written to disk.

## Positions

`line` and `character` are 1-based, in requests and in results. `positions_degraded` appears only for servers that do not use UTF-16: `"request"` means the queried position was sent unconverted, so the result may describe a different symbol and should not be trusted; `"response"` means only returned `character` offsets may be inexact.

## Aim by name

Where a tool takes `symbol_name`, prefer it to counting columns, optionally narrowed by `symbol_kind` and `container`, for a symbol defined in the file. The result then carries `resolved_symbol` with the position that was queried. A name matching several symbols, none, or an unverifiable position fails with the candidates or the reason instead of guessing: retry with the narrowing fields or with `line` and `character`. `{{get_document_symbols}}` and `{{workspace_symbol_search}}` find names and files.

## Enclosing symbols

`context: "enclosing_symbol"` attaches `enclosing_symbol` to each location or diagnostic. Its `status` is `resolved` (with `name_path`, `kind`, `range`, `fidelity`), `top_level` (no symbol contains it), or `not_computed` / `unavailable` (with a `reason`): nothing is known then, never read it as top level. It costs one documentSymbol request per distinct file, capped per call; `enrichment` reports the files enriched or skipped and `cut_short`. Ask for it only when you need the callers' names.

## Read incompleteness signals

- `indexing_in_progress: true`: the server was loading, or its load state could not be settled. Retry before concluding that something is unused or clean.
- `truncated: true`: more results exist than were returned.
- `index_coverage` on an empty result: the server may not index other files, so it is not proof of absence.
- `out_of_workspace: true`: not provably inside a configured workspace root.
- `workspace_root` on a location result: relative `uri` values are resolved against it. Resolve one and pass the resulting absolute path, not the relative value, as `file_path`.
- A retryable error (server initializing, workspace indexing) means: wait and call again.

## Diagnostics

`{{get_diagnostics}}` pulls fresh results for one file. `{{get_cached_diagnostics}}` returns what the server already published, without new analysis. Read `availability`: only an empty `published` list means no diagnostics; `hint` entries tagged `unnecessary` or `deprecated` are not errors. `push_notifications_degraded: true` means push-only diagnostics are missing. After editing files, `{{get_server_messages}}` and `{{get_server_logs}}` explain a server that stays silent.

## Apply returned edits

`{{rename_symbol}}`, `{{get_code_actions}}`, `{{format_document}}` and `{{format_range}}` only propose edits. Apply `changes` in order, including file operations. If `dropped` is non-empty the edit is incomplete: do not apply it blindly. `{{prepare_rename}}` checks a position before renaming.

## Navigation

`{{get_definition}}`, `{{go_to_declaration}}`, `{{go_to_type_definition}}` and `{{go_to_implementation}}` locate a symbol; `{{get_references}}` lists its uses. For call graphs call `{{prepare_call_hierarchy}}`, then `{{get_incoming_calls}}` or `{{get_outgoing_calls}}` with a returned item; for types `{{prepare_type_hierarchy}}`, then `{{get_supertypes}}` or `{{get_subtypes}}`.

## Support and recovery

`{{get_tool_support}}` shows which tools work for which languages without a failing call. `{{restart_server}}` kills and restarts a wedged or stale server; use it as a last resort.
