# Configuration Reference

In this chapter you find every key of `mcpls.toml`, with type, default and rules. For a guided introduction read [Configuration](../guide/configuration.md) first. Unknown keys are rejected at startup.

## File structure

```text
[mcp]                   # optional presentation overrides
[workspace]             # optional workspace settings and limits
[[workspace.language_extensions]]   # optional, repeatable
[[lsp_servers]]         # one table per language server
[lsp_servers.heuristics]
[lsp_servers.initialization_options]
[lsp_servers.settings]
[lsp_servers.env]
```

Where the file is found is described in [Command Line and Environment](cli.md#--config).

## `[mcp]`

Overrides the text mcpls reports about itself. Every field is optional; omitting one keeps the built-in text. `serverInfo.name`, `version` and `website_url` are not configurable.

| Key | Overrides | Default | Maximum |
|-----|-----------|---------|---------|
| `title` | `serverInfo.title` | `MCPLS - MCP to LSP Bridge` | 128 bytes |
| `description` | `serverInfo.description` | `Universal MCP to LSP bridge exposing language server code intelligence as MCP tools` | 1024 bytes |
| `instructions` | `ServerInfo.instructions` | Built-in capability text | 4096 bytes |
| `tool_prefix` | Every tool name, as `{tool_prefix}_{tool}` | No prefix | 32 bytes |
| [`tools`](#tools) | Which tools are listed, callable and reported | Every tool | |
| [`location_format`](#location_format) | How the five location tools spell each `uri` | `"uri"` | |

Limits are in UTF-8 bytes. A whitespace-only value is rejected as empty; omit the key instead. `instructions` replaces the built-in text rather than appending to it. `tool_prefix` may contain only ASCII letters, digits, `_` and `-`, and must start and end with a letter or digit.

### `tools`

Limits which tools mcpls offers, for example to keep an assistant to read-only navigation or to save context. Set exactly one of `enabled` or `disabled`, naming tools without the `tool_prefix`:

```toml
[mcp]
tools = { enabled = ["get_hover", "get_definition", "get_references"] }
```

```toml
[mcp]
tools = { disabled = ["restart_server"] }
```

A tool that is not exposed:

- is absent from `tools/list` and cannot be called;
- is left out of `get_tool_support`;
- is named as disabled in the [tool-usage skill](../tools/overview.md#the-tool-usage-skill);
- is not named in other tools' descriptions, in error hints, in the skill or in the built-in instructions, which also list a capability only while one of its tools is exposed. With a `tool_prefix`, every tool name in that text carries the prefix.

A configured `instructions` text, and messages that language servers send, are shown as written.

The selection is fixed for the life of the process. Startup fails for an unknown or prefixed name, for both keys or neither, for an empty `enabled`, and for a `disabled` list that covers every tool.

> [!IMPORTANT]
> This is not access control. It restricts tools only: [diagnostics resources](../advanced/diagnostics.md#diagnostics-as-mcp-resources) stay readable and subscribable even when `get_diagnostics` and `get_cached_diagnostics` are disabled.

### `location_format`

`"uri"` (default) or `"relative"`. Absolute paths repeated in every entry take much of a long reference list. With `"relative"`, the five location tools (`get_definition`, `get_references`, `go_to_implementation`, `go_to_type_definition`, `go_to_declaration`) state the workspace root once and shorten the `uri` values under it. See [Relative location URIs](../tools/overview.md#relative-location-uris).

```toml
[mcp]
location_format = "relative"
```

## `[workspace]`

### `roots`

Array of strings. Default `[]`, meaning the process working directory.

Directories the servers analyze. A server without workspace folder support sees only the first one, so it can return empty results for a project in a later root; mcpls logs a warning when such a server is given more than one root. Set [`root_uri = "per_root"`](#root_uri) on its entry to run one server per root, which is the default for phpactor. Each must exist and is canonicalized before any server starts. An empty string is rejected. A relative root resolves against the directory of the config file when the file was named explicitly (`--config`, `MCPLS_CONFIG`, or a trusted project-local file), and against the process working directory when the file came from the user config directory. A file path is also accepted under a root-level system symlink spelling of a root (for example `/tmp/proj` for a root at `/private/tmp/proj` on macOS); links deeper in the tree are not admitted.

### `position_encodings`

Array of `"utf-8"`, `"utf-16"`, `"utf-32"`. Default `["utf-8", "utf-16"]`.

Encodings offered to each server during `initialize`, in order. Must be non-empty. See [Positions and Encodings](../advanced/positions.md).

### `heuristics_max_depth`

Integer, at most 64. Default `10`.

How deep the recursive project-marker search goes.

### `max_documents`

Integer. Default `100`; `0` disables the limit.

Documents kept open at once. At the limit the least recently used unlocked document is closed; if every document is in use, the call fails with a "document limit exceeded" error.

### `max_file_size`

Integer, bytes. Default `10485760` (10 MiB); `0` disables the limit. Values above `1073741824` (1 GiB) are rejected.

Largest file mcpls opens; larger files fail with a "file size limit exceeded" error.

### `max_concurrent_server_starts`

Integer, at least 1. Default `8`.

Servers starting at the same time. Others start as earlier ones finish `initialize`, in configuration order.

### `indexing_ready_timeout_seconds`

Integer, above 3 and below 60. Default `30`.

How long whole-workspace queries (hover, definition, references, rename, completions, code actions, call hierarchy) wait for the routed server to finish indexing, once a readiness signal has shown that indexing is in progress. It also bounds every wait of [the calls that wait for the load to settle](../advanced/lifecycle.md#requests-that-wait-for-the-load-to-settle), including their 2 second cold window.

### `language_extensions`

Array of tables with `extensions` (array of strings, no leading dot, case-sensitive) and `language_id`. Default: the 30 mappings below.

```toml
[[workspace.language_extensions]]
extensions = ["py", "pyi", "pyw"]
language_id = "python"
```

Supplying any mapping replaces the defaults, so include every language you use.

The defaults apply whenever `language_extensions` is omitted, with or without a `[workspace]` table, so setting only `roots` keeps the 30 mappings. Writing `language_extensions = []` removes them. In every case, the [`file_patterns`](#file_patterns) of your servers add their own mappings, so a file served by a configured server is still recognized.

#### Default language mappings

| Language | Extensions | Language ID |
|----------|-----------|-------------|
| Rust | rs | rust |
| Python | py, pyw, pyi | python |
| JavaScript | js, mjs, cjs | javascript |
| TypeScript | ts, mts, cts | typescript |
| TypeScript React | tsx | typescriptreact |
| JavaScript React | jsx | javascriptreact |
| Go | go | go |
| C | c, h | c |
| C++ | cpp, cc, cxx, hpp, hh, hxx | cpp |
| Java | java | java |
| Ruby | rb | ruby |
| PHP | php | php |
| Swift | swift | swift |
| Kotlin | kt, kts | kotlin |
| Scala | scala, sc | scala |
| Zig | zig | zig |
| Lua | lua | lua |
| Shell | sh, bash, zsh | shellscript |
| JSON | json | json |
| TOML | toml | toml |
| YAML | yaml, yml | yaml |
| XML | xml | xml |
| HTML | html, htm | html |
| CSS | css | css |
| SCSS | scss | scss |
| Less | less | less |
| Markdown | md, markdown | markdown |
| C# | cs | csharp |
| F# | fs, fsi, fsx | fsharp |
| R | r, R | r |

## `[[lsp_servers]]`

One table per language server.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `language_id` | string | required | Language identifier sent to the server |
| `command` | string | required | Executable, on `PATH` or absolute |
| `args` | array of strings | `[]` | Command-line arguments; must not contain a NUL byte. For `clangd`, mcpls appends result-limit and log options you did not write ([details](../guide/language-servers.md)) |
| `file_patterns` | array of strings | `[]` | Files this server serves ([forms](#file_patterns)) |
| `timeout_seconds` | integer, 1 to 900 | `30` | The `initialize` handshake |
| `request_timeout_seconds` | integer, 1 to 900 | `30` | Each LSP request behind a tool call |
| `initialization_options` | table | none | Sent in `initialize` |
| `settings` | table | none | Pushed after `initialized` |
| `env` | table of strings | `{}` | Environment variables for the server, size-limited ([`env`](#env)) |
| `heuristics` | table | none | Project markers |
| `name` | string | the `language_id` | Routing identity |
| `handles` | array of strings | unset (catch-all) | Routing values this server serves |
| `indexing` | `"disabled"` | unset | Opt out of indexing gating |
| `selection` | `"explicit"` or `"auto"` | `"explicit"` | Lets mcpls choose the server: native TypeScript 7, or `ty` in place of pyright ([details](#selection)) |
| `start` | `"eager"` or `"on_demand"` | `"eager"` | When the server starts ([details](#start-and-idle_stop_seconds)) |
| `idle_stop_seconds` | integer, 60 to 86400 | unset (never) | Stop an idle server ([details](#start-and-idle_stop_seconds)) |
| `client_file_watching` | `"enabled"` or `"disabled"` | by server | Report file changes to the server ([details](#client_file_watching)) |
| `root_uri` | `"workspace"`, `"none"` or `"per_root"` | `"none"` for TypeScript and JavaScript, `"per_root"` for phpactor, else `"workspace"` | Whether `initialize` carries `rootUri`, and whether each root gets its own server ([details](#root_uri)) |

### `file_patterns`

mcpls routes a file by its extension, or by its name when it has none, so a pattern only maps one extension or one extensionless name to this server's `language_id`.

- A final segment `*.EXT`, where `EXT` is letters, digits, `_`, `-` or `+`, for example `**/*.rs`. The directory part (`**/`, `src/**/`) is accepted and ignored.
- One pattern per extension: `["**/*.cpp", "**/*.h"]`. Brace expansion is not supported.
- An extensionless file by bare name, `NAME` or `**/NAME`, such as `Makefile`. The name is letters, digits, `_`, `-` or `+`, case-sensitive, with no directory part other than `**/`.
- Everything else is rejected at startup with an error naming the entry and pattern: character classes, `?`, `src/**`, `**/*`, dotfiles and dotted names (`.eslintrc`, `Makefile.am`), single files (`src/main.rs`) and multi-part extensions (`**/*.tar.gz`).

A file with no mapping fails with `no LSP server configured for language: plaintext`, followed by the file's extension or name and the configured patterns.

### `timeout_seconds` and `request_timeout_seconds`

`timeout_seconds` bounds the `initialize` handshake only. Raise it for servers that load a large project before answering, such as OmniSharp on a big solution.

`request_timeout_seconds` bounds one request attempt. When a server answers "content modified" (`-32802`), mcpls retries up to 4 attempts in total with 0.5 s, 1 s and 2 s of backoff, so the worst-case latency of one tool call is `4 * request_timeout_seconds + 3.5` seconds, plus `timeout_seconds` if a respawn is needed. Completions are further capped at 10 seconds. The shutdown request during teardown uses a fixed 5 seconds.

### `initialization_options` and `settings`

Free-form tables in the server's own vocabulary. Top-level dotted keys expand into nested objects, while keys inside values are left untouched. An empty `settings` table is rejected. A TOML datetime in either table is a load error, because JSON has no datetime type; write it as a string.

```toml
[lsp_servers.initialization_options]
cargo.features = "all"

[lsp_servers.settings]
"python.analysis.typeCheckingMode" = "strict"
```

For `typescript-language-server`, mcpls adds `tsserver.path` automatically unless you set it, or set other options without it ([TypeScript](../advanced/typescript.md)).

### `env`

The server does not inherit mcpls's environment. It is cleared, then `PATH`, `HOME`, `USERPROFILE`, `TMPDIR`, `TEMP`, `TMP` and the Windows system variables are passed on, and then `env` is applied and can override any of them. Setting `PATH` replaces the passthrough value. On Unix, your `PATH` is searched first, so a bare `command` becomes unresolvable unless your `PATH` contains it; Windows falls back to the parent's `PATH`. To add a directory, give an absolute `command` instead.

The table is checked when the configuration loads, and a violation names the server and the variable:

- A name or value must not contain a NUL byte, and a name must not contain `=`.
- One entry (`NAME=value` plus a terminator) is at most 128 KiB, or 32767 characters on Windows.
- The whole table is at most 128 KiB, which leaves room for the inherited environment and the arguments.
- On Windows, names that differ only in case, such as `Path` and `PATH`, are one variable and count as a duplicate.

Values are never printed in logs or debug output.

### `heuristics`

```toml
[lsp_servers.heuristics]
project_markers = ["Cargo.toml", "rust-toolchain.toml"]
```

The server starts if any marker exists in the workspace tree, searched to `heuristics_max_depth` and skipping directories such as `node_modules`, `target` and `.git`. An empty list, or no table, means the server always starts.

### `name`

The routing identity, used by `--allow-server`, `--allow-root-uri`, `restart_server` and error messages. Two servers may share a `language_id`, but each needs a distinct identity.

### `handles`

Restricts a server to exactly the listed routing values; unset means catch-all, serving every tool no other server claims for that language. The values are routing identifiers, not tool names:

| `handles` value | Tools it governs |
|-----------------|------------------|
| `hover` | `get_hover` |
| `definition` | `get_definition` |
| `type_definition` | `go_to_type_definition` |
| `declaration` | `go_to_declaration` |
| `implementation` | `go_to_implementation` |
| `references` | `get_references` |
| `diagnostics` | `get_diagnostics` and `get_cached_diagnostics` |
| `rename` | `rename_symbol`, `prepare_rename`, `get_file_rename_edits` |
| `completions` | `get_completions` |
| `signature_help` | `get_signature_help` |
| `document_symbols` | `get_document_symbols` |
| `workspace_symbols` | `workspace_symbol_search` |
| `format_document` | `format_document` |
| `format_range` | `format_range` |
| `code_actions` | `get_code_actions` |
| `call_hierarchy` | `prepare_call_hierarchy`, `get_incoming_calls`, `get_outgoing_calls` |
| `type_hierarchy` | `prepare_type_hierarchy`, `get_supertypes`, `get_subtypes` |
| `document_highlights` | `get_document_highlights` |
| `inlay_hints` | `get_inlay_hints` |
| `selection_range` | `get_selection_ranges` |
| `folding_range` | `get_folding_ranges` |

The hierarchy values each govern one route, because an item is meaningful only to the server that produced it. Both diagnostics tools share a route so they are always answered by the same server.

Rules:

- At most one server per language may omit `handles`, and a tool may be claimed by one server per language.
- If two servers for one language are both applicable in the same workspace and share an identity, both omit `handles`, or both claim a tool, mcpls refuses to start and names the entries. Mutually exclusive `heuristics` make a pair unambiguous.
- If the server a tool is routed to fails to spawn, the tool falls back to the language's catch-all, if one is running. Otherwise it reports that no server is available, and never falls back to a server that declined it through `handles`.
- When a language has no catch-all, mcpls logs a warning naming the routing values no server claims.
- `workspace_symbol_search` has no language. It is sent to every server that claims `workspace_symbols` and to every catch-all, merged and [ranked](../tools/code-intelligence.md#workspace_symbol_search), and fails only if none of them answers.

### `indexing`

Set to `"disabled"` to exempt this server from indexing-readiness gating, for a server whose readiness signal is unreliable or too slow to use as a gate. It also turns off the [cold window and load waits](../advanced/lifecycle.md#requests-that-wait-for-the-load-to-settle) of rename, references and the hierarchy walks, so their answers are returned as the server gives them.

### `selection`

`"auto"` lets mcpls choose what to run. It is valid only on a `typescript-language-server` or `pyright-langserver` command, and it is written on the generated default `typescript` and `python` entries. `"explicit"` runs `command` as written.

- **TypeScript.** mcpls may replace `command` and `args` with the native TypeScript 7 server. See [TypeScript](../advanced/typescript.md#option-2-let-mcpls-choose).
- **Python.** When `pyright-langserver` is not on the server's `PATH` and `ty` is, outside every workspace root, mcpls runs `ty server` instead and logs it. The server is then known as `ty`, unless the entry has an explicit `name`, more than one entry was replaced or an entry already has that id; in those cases it keeps the entry's id. `--allow-server` still takes the entry's id.

### `start` and `idle_stop_seconds`

`start = "on_demand"` leaves the server stopped until a request needs it. `idle_stop_seconds` stops a server, eager or on-demand, that has had no request for that long; the next request starts it again. An unknown `start` value or a number outside 60 to 86400 is a startup error.

```toml
[[lsp_servers]]
language_id = "go"
command = "gopls"
file_patterns = ["**/*.go"]
start = "on_demand"
idle_stop_seconds = 900
```

Which calls start a server, and what a stop discards, is in [Start on demand and stop when idle](../advanced/lifecycle.md#start-on-demand-and-stop-when-idle).

### `client_file_watching`

Whether mcpls offers the server `workspace/didChangeWatchedFiles` and reports on-disk changes to it. Unset, every server gets the offer except one whose program is `rust-analyzer`, which watches files itself. `"enabled"` or `"disabled"` overrides that. The key has no effect in an [untrusted workspace](../advanced/untrusted-mode.md), where file watching is always off, or on platforms other than Linux, macOS and Windows. See [File watching](../advanced/lifecycle.md#file-watching).

### `root_uri`

`"workspace"` sends the first workspace root as `rootUri`, which a server without workspace folder support needs; `"none"` sends null. `workspaceFolders` carries every root with either. `"per_root"` runs [one server per root](#one-server-per-root), for a server that analyzes only the project named by `rootUri`.

The default depends on the entry: `"none"` for the languages `typescript`, `javascript`, `typescriptreact` and `javascriptreact` in any letter case, whatever the `command`; `"per_root"` for a `phpactor` command; `"workspace"` for every other. `typescript-language-server` uses `rootUri` to look up the workspace's own `tsserver`, so set `"workspace"` or `"per_root"` on such an entry only if you want that ([TypeScript](../advanced/typescript.md#rooturi)). In an [untrusted workspace](../advanced/untrusted-mode.md) a server gets `rootUri` only with [`--allow-root-uri`](cli.md#--workspace-trust-and---allow-server).

A server that gets `rootUri` and has no workspace folder support sees only the first of `workspace.roots`; mcpls logs a warning when a server that reports no such support is given more. It does not warn for clangd and `typescript-language-server`, which serve files of every root without reporting the support.

#### One server per root

With `"per_root"`, mcpls runs a server for each workspace root in which the entry's [`project_markers`](#heuristics) are found, for at most 8 roots, in the order of `workspace.roots`. Give such an entry `project_markers`: an entry without them matches every root.

- Every workspace root belongs to one of these servers: the one of the innermost matching root that contains it, else the first. Each server gets its own root as `rootUri` and first workspace folder, followed by the other roots that belong to it, and is told about file changes only below them.
- A file goes to the server of the innermost root that contains it. Diagnostics a server publishes for a file of another server are dropped.
- A request about a symbol, such as `get_references`, `rename_symbol` or a call hierarchy, goes to one server, so uses in the roots of the other servers are missing without a notice. With nested roots, a symbol declared in the inner root loses its uses in the outer one.
- A single server keeps the entry's id. Two or more are called `<id>#1`, `<id>#2` and so on, logged at startup with their roots. `restart_server` accepts such an id, or the entry's id for all of them. The `server` filter of the log and message tools takes the numbered ids, while `--allow-server` and `--allow-root-uri` take the entry's id.
- [`workspace_symbol_search`](../tools/code-intelligence.md#workspace_symbol_search) asks all of them and starts the ones that are dormant or have crashed.
- Each is a server of its own for [`start` and `idle_stop_seconds`](#start-and-idle_stop_seconds) and for `max_concurrent_server_starts`, and uses its own memory.

phpactor runs PHP code of the root it is given, so this default runs that code for every matching root ([Security and Trust](../advanced/security.md)). `root_uri = "workspace"` keeps a single server.

## Complete examples

### Python, Go and TypeScript

```toml
[workspace]
roots = ["/Users/you/projects/myapp"]

[[lsp_servers]]
language_id = "python"
command = "pyright-langserver"
args = ["--stdio"]
file_patterns = ["**/*.py"]
timeout_seconds = 45

[lsp_servers.initialization_options]
python.analysis.typeCheckingMode = "basic"
python.analysis.autoSearchPaths = true

[[lsp_servers]]
language_id = "go"
command = "gopls"
file_patterns = ["**/*.go"]

[lsp_servers.initialization_options]
analyses.unusedparams = true
staticcheck = true

[[lsp_servers]]
language_id = "typescript"
command = "typescript-language-server"
args = ["--stdio"]
file_patterns = ["**/*.ts", "**/*.tsx", "**/*.js", "**/*.jsx"]

[lsp_servers.initialization_options]
preferences.quotePreference = "single"
preferences.importModuleSpecifierPreference = "relative"
```

### Everything at once

```toml
[mcp]
title = "My Custom Bridge"
description = "Internal LSP bridge for Acme Corp"
instructions = "Use get_hover before get_definition."
tool_prefix = "optics"

[workspace]
roots = ["/path/to/project"]
position_encodings = ["utf-8", "utf-16"]
heuristics_max_depth = 10
max_documents = 100
max_file_size = 10485760
max_concurrent_server_starts = 8
indexing_ready_timeout_seconds = 30

[[workspace.language_extensions]]
extensions = ["nu"]
language_id = "nushell"

[[lsp_servers]]
language_id = "rust"
command = "rust-analyzer"
args = []
file_patterns = ["**/*.rs"]
timeout_seconds = 30
request_timeout_seconds = 30

[lsp_servers.heuristics]
project_markers = ["Cargo.toml", "rust-toolchain.toml"]

[lsp_servers.initialization_options]
cargo.features = "all"
checkOnSave.command = "clippy"
```

## What's Next

If a configuration does not behave as you expect, see [Troubleshooting](../guide/troubleshooting.md).
