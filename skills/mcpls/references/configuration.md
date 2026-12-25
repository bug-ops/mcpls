# mcpls.toml — configuration reference

Compact field tables for `mcpls.toml`. This is a schema reference, not a tutorial —
for worked examples per language, see
[Configuration Reference](https://bug-ops.github.io/mcpls/reference/config.html)
and [Complete Examples](https://bug-ops.github.io/mcpls/reference/config.html#complete-examples).

## `[mcp]` fields

Controls what mcpls reports over MCP; every field is optional and independent, with
mcpls's built-in behavior when omitted. `serverInfo.name`,
`version`, and `website_url` are not configurable here.

| Field | Type | Default | Max size | Notes |
|---|---|---|---|---|
| `title` | string | `"MCPLS - MCP to LSP Bridge"` | 128 bytes | Overrides `serverInfo.title`. |
| `description` | string | `"Universal MCP to LSP bridge exposing language server code intelligence as MCP tools"` | 1024 bytes | Overrides `serverInfo.description`. |
| `instructions` | string | built-in capability blurb | 4096 bytes | **Replaces** `ServerInfo.instructions` entirely — does not append to the built-in text. Read it at connection time instead of assuming the built-in blurb; see the note below. |
| `tool_prefix` | string | unprefixed tool names | 32 bytes | Prefixes every tool name with `{tool_prefix}_`, so a client running multiple mcpls bridges can tell their tools apart. Charset `[A-Za-z0-9_-]`, must start/end with a letter or digit. |
| `tools` | table with `enabled` or `disabled` | every tool | — | Names without the prefix, e.g. `{ disabled = ["restart_server"] }`. Exactly one key; an unknown name, an empty `enabled` or disabling every tool fails startup. Hidden tools are not listed, callable or reported by `get_tool_support`. Not access control: MCP resources are unaffected. |
| `location_format` | `"uri"` or `"relative"` | `"uri"` | — | `"relative"` makes `get_definition`, `get_references`, `go_to_implementation`, `go_to_type_definition` and `go_to_declaration` state `workspace_root` once and shorten `uri` values under it; other locations stay absolute. |

Limits are UTF-8 bytes, not characters, and apply to the raw configured string,
including surrounding whitespace — a whitespace-only value is rejected as empty
rather than checked against the byte cap.

## `[workspace]` fields

| Field | Type | Default | Notes |
|---|---|---|---|
| `roots` | array of strings | `[]` | Workspace root directories. Empty array auto-detects from the current directory. |
| `position_encodings` | array of strings | `["utf-8", "utf-16"]` | Preferred LSP position encodings (`utf-8`, `utf-16`, `utf-32`), offered to each spawned server during the `initialize` handshake in the listed order. A preference, not a restriction — per the LSP spec, UTF-16 is a mandatory fallback a server may still choose even if omitted here. |
| `language_extensions` | array of `{extensions, language_id}` | the 30 built-in mappings; `[]` removes them | Custom or overriding file-extension → language-ID mappings. Omitting the key keeps the built-ins, also in a `[workspace]` table that sets other fields (e.g. just `roots`). Supplying any mapping replaces them all — list every language you need, not just the new one. |
| `heuristics_max_depth` | integer | `10` | Recursion depth for `heuristics.project_markers` search (see below). Maximum `64`; larger values are rejected at startup. |
| `max_concurrent_server_starts` | integer | `8` | Upper bound on LSP servers starting at the same time; the rest start as earlier ones settle. Rejects `0`. |

## `[[lsp_servers]]` fields

Each entry defines one language server; a language may have multiple entries (see
`handles` below).

| Field | Type | Required | Default | Notes |
|---|---|---|---|---|
| `language_id` | string | yes | — | e.g. `rust`, `python`, `typescript`. |
| `command` | string | yes | — | Executable name (resolved via `PATH`) or absolute path. |
| `args` | array of strings | no | `[]` | e.g. `["--stdio"]` for servers that need it. |
| `file_patterns` | array of glob strings | no | `[]` | e.g. `["**/*.rs"]`. Determines which files route to this server. |
| `name` | string | no | the `language_id` | Explicit routing identity. Required when two servers share one `language_id`, so each has a distinct identity. |
| `handles` | array of routing values | no | unset = catch-all | Restricts a server to specific tools; see [Tool routing](#tool-routing-handles) below. |
| `timeout_seconds` | integer | no | `30` | Timeout for the `initialize` handshake only. Must be 1 to 900; rejected at load time otherwise. |
| `request_timeout_seconds` | integer | no | `30` | Timeout per individual LSP request after initialization (hover, definition, etc.), independent of `timeout_seconds`. Must be 1 to 900; rejected at load time otherwise. Worst case per tool call: `4 * request_timeout_seconds + 3.5s` (retry budget on `-32802` responses). The completions timeout is `min(request_timeout_seconds, 10s)` — a value below 10 lowers the completions cap too; values above 10 are capped at 10. |
| `initialization_options` | table | no | `{}` | Server-specific options passed in the LSP `initialize` request, e.g. `cargo.features = "all"` for rust-analyzer. For `typescript-language-server`, mcpls adds `tsserver.path` (the bundled tsserver) unless you set it or set other options without it. |
| `settings` | table | no | unset | Per-server settings pushed in `workspace/didChangeConfiguration` after `initialized` and served on `workspace/configuration`. Top-level dotted keys expand into nested tables (`"python.analysis.typeCheckingMode" = "strict"`); keys inside a value are left as written (gopls `"ui.semanticTokens"`). Must not be empty and must not contain TOML datetimes. Use the server's own section names (`rust-analyzer.*`, `python.*`, `gopls`, ...): other keys are silently ignored by the server. Setting it also advertises `workspace.configuration`, and servers that pull configuration after each push (rust-analyzer, jdtls) then replace what `initialization_options` set, so do not combine both unless `settings` repeats those options (mcpls warns). |
| `env` | table | no | `{}` | See [Environment passthrough](#environment-passthrough-env) below. |
| `heuristics.project_markers` | array of strings | no | unset | Marker files/directories that make this server applicable. mcpls searches for them recursively through the workspace tree up to `heuristics_max_depth` levels, skipping `node_modules`, `target`, and `.git`, e.g. `["pyproject.toml"]`. |
| `indexing` | `"disabled"` | no | unset | Exempts this server from indexing-readiness gating, for a server whose readiness signal is unreliable or too slow. It also turns off the cold window and load waits of rename, references and the hierarchy walks, so their answers are returned as the server gives them. |
| `selection` | `"explicit"` or `"auto"` | no | `"explicit"` | Valid only on a `typescript-language-server` or `pyright-langserver` command. `"auto"` lets mcpls replace `command` and `args`: with the native TypeScript 7 server, or with `ty server` when pyright is not on `PATH`. |
| `start` | `"eager"` or `"on_demand"` | no | `"eager"` | `"on_demand"` starts the server on the first tool call routed to it (or `restart_server` naming it), not at startup. Cache and resource reads and a fanned-out `workspace_symbol_search` do not start it. `get_tool_support` reports it as `not_started` (`on_demand`), with coverage `unknown` for tools only it serves; call the tool to start it. |
| `idle_stop_seconds` | integer | no | unset (never) | Stops a server, eager or on-demand, that has had no request for this long; the next request starts it again. Its open documents and cached diagnostics are discarded. Must be 60 to 86400. |
| `client_file_watching` | `"enabled"` or `"disabled"` | no | enabled for every command but `rust-analyzer` | Whether mcpls offers `workspace/didChangeWatchedFiles` and reports on-disk changes to servers that register watchers. Linux, macOS and Windows only; always off in an untrusted workspace. |
| `root_uri` | `"workspace"`, `"none"` or `"per_root"` | no | `"none"` for TypeScript and JavaScript, `"per_root"` for phpactor, else `"workspace"` | Whether `initialize` carries a workspace root as `rootUri`, which a server without workspace folder support needs. `"per_root"` runs one server for each root holding the entry's `project_markers` (at most 8), named `<id>#1`, `<id>#2`, ... when there are several; give such an entry markers. TypeScript and JavaScript `language_id` values, including the react ones and in any letter case, default to `"none"`, because an unpinned `typescript-language-server` uses `rootUri` to run the workspace's `tsserver`. Sent in an untrusted workspace only with `--allow-root-uri`. |

## Tool routing (`handles`)

`handles` values are routing identifiers, not MCP tool names — most match directly,
a few map many-to-one:

| `handles` value | MCP tool(s) it governs |
|---|---|
| `hover` | `get_hover` |
| `definition` | `get_definition` |
| `type_definition` | `go_to_type_definition` |
| `declaration` | `go_to_declaration` |
| `implementation` | `go_to_implementation` |
| `references` | `get_references` |
| `diagnostics` | `get_diagnostics` (pull) **and** `get_cached_diagnostics` (same route serves both) |
| `rename` | `rename_symbol`, `prepare_rename`, `get_file_rename_edits` |
| `completions` | `get_completions` |
| `signature_help` | `get_signature_help` |
| `document_symbols` | `get_document_symbols` |
| `workspace_symbols` | `workspace_symbol_search` (see the special case below) |
| `format_document` | `format_document` |
| `format_range` | `format_range` |
| `selection_range` | `get_selection_ranges` |
| `folding_range` | `get_folding_ranges` |
| `code_actions` | `get_code_actions` |
| `call_hierarchy` | `prepare_call_hierarchy`, `get_incoming_calls`, `get_outgoing_calls`, sharing one route: an incoming/outgoing-calls lookup only makes sense against the server that produced the originating call-hierarchy item |
| `inlay_hints` | `get_inlay_hints` |
| `type_hierarchy` | `prepare_type_hierarchy`, `get_supertypes`, `get_subtypes`, sharing one route like call hierarchy |
| `document_highlights` | `get_document_highlights` |

Rules:

- Each language may have one, and only one, server without `handles` set; that
  unrestricted server catches every tool the other servers for the language don't
  explicitly claim.
- A tool may be claimed by only one server per language.
- If the server routed to a tool fails to spawn, that tool falls back to the
  language's catch-all (if running); otherwise the call fails naming "no server
  available" rather than silently reaching a server that explicitly declined it via
  `handles`.
- `workspace_symbol_search` is the one tool with no document to route on. It is sent to
  every server that claims `workspace_symbols` and to every catch-all, whatever its
  language; the results are merged and ranked, and the call fails only if none answers.

## Ambiguous configs fail at startup, not silently

A startup check looks for any pair of servers configured for the same language that
would both be active in the same workspace at once (per `heuristics.project_markers`).
If that pair also collides on routing — same `name`, both lacking `handles`, or both
claiming an identical tool — mcpls refuses to start rather than pick one arbitrarily,
and the error names the conflicting `[[lsp_servers]]` entries. Two servers whose
`heuristics.project_markers` are mutually exclusive never overlap in one workspace, so
that combination is not flagged and starts fine.

## Environment passthrough (`env`)

Spawned LSP server processes do **not** inherit mcpls's full environment — this is a
deliberate security boundary, not an oversight. Each child's environment is cleared,
then a minimal allowlist is passed through from mcpls's own process (`PATH`, `HOME`,
`USERPROFILE`, `TMPDIR`/`TEMP`/`TMP` on every platform, plus Windows loader
essentials), and only then is the server's `[lsp_servers.env]` table applied on top,
so entries there can override the passthrough.

Use `env` to restore anything a server needs beyond that allowlist: proxy settings,
`VIRTUAL_ENV`/`PYTHONPATH`, or toolchain variables a `build.rs` reads (`DATABASE_URL`,
`LIBCLANG_PATH`, `SSH_AUTH_SOCK`, …). Values here are written literally into
`mcpls.toml`, a file that's often committed to VCS — don't put real secrets in it;
and forwarding `SSH_AUTH_SOCK` hands the ssh-agent socket to the spawned LSP
process, so only do so for servers you trust.

**`PATH` caution:** an `env.PATH` entry overwrites the passthrough value rather than
extending it, and the two platforms then behave differently. On Unix, a bare
`command` with no directory component is now resolved against your override, so it
stops working unless you kept the original directory in it; on Windows the loader
still consults the parent process's `PATH` as a fallback after your override, so the
same mistake is less likely to break anything. If you just need to add one directory,
give `command` an absolute path instead of touching `PATH` at all.
