# Limits and Known Constraints

In this chapter you find every boundary mcpls enforces or cannot cross, in one place. Use it to plan a deployment, and to recognize a limit when a result looks cut short.

## Prerequisites

- Familiarity with the [configuration](../guide/configuration.md) and the [tool conventions](../tools/overview.md).

## Resource limits you can configure

| Limit | Default | Where to change it |
|-------|---------|--------------------|
| Open documents | 100 (least recently used closed first) | `workspace.max_documents` |
| Largest file opened | 10 MiB (at most 1 GiB) | `workspace.max_file_size` |
| Servers starting at once | 8 | `workspace.max_concurrent_server_starts` |
| Wait for indexing | 30 s (above 3, below 60) | `workspace.indexing_ready_timeout_seconds` |
| Cold window before rename, references and hierarchy walks | 2 s after the server's handshake | Not configurable |
| Handshake timeout | 30 s (1 to 900) | `timeout_seconds` |
| Request timeout | 30 s (1 to 900) | `request_timeout_seconds` |
| Project-marker search depth | 10 (at most 64) | `workspace.heuristics_max_depth` |
| `mcp.title`, `description`, `instructions`, `tool_prefix` | 128, 1024, 4096 and 32 bytes | `[mcp]` |

## Limits that are fixed

Source files must be UTF-8: a request on any other file fails with an invalid-params error.

| Limit | Value |
|-------|-------|
| Completion request | 10 s, whatever `request_timeout_seconds` says |
| Retries on "content modified" | 4 attempts, 3.5 s of total backoff |
| `shutdown` request to a server | 5 s |
| Child exit grace after shutdown | 3 s |
| `restart_server` cooldown | 5 s per server |
| Respawn backoff | 1 s growing to 30 s |
| Server ids per `restart_server` call | 64 |
| Diagnostics cache | 1000 files |
| Server log buffer, server message buffer | 100 and 50 entries per server, each text at most 256 KiB, so at worst about 38 MiB of text per server |
| Completion and signature help documentation | 512 bytes per text, 16 KiB per call |
| Symbol names in results | 256 bytes |
| Diagnostic `source`; related entries per diagnostic; each related message | 128 bytes; 8; 1024 bytes |
| Diagnostics sent with a code action request | 64 |
| Indentation inference for formatting | the first 500 lines, up to 64 KiB |
| `resources/list` cursor | 64 KiB |
| Subscriptions per session | 1000 |
| Diagnostics sweep | every 2 s; 64 subscribed files per tick; 256 unsubscribed companion files per server |
| `idle_stop_seconds` | 60 to 86400 |
| File watching, per server | 64 registrations, 512 patterns, 1024 bytes per pattern; 1,024 watchers parsed per registration request. What is past a limit is dropped |
| Walk before a server starts (Linux, macOS) | 1 s budget, 100,000 entries, 32 MiB of paths; the start waits at most 1.5 s, plus 50 ms |
| Directories watched one by one (Linux) | 65,536 per process; beyond it a root is partly watched and swept every 2 minutes |
| A directory that appears at once | 10,000 files or 10,000 subdirectories listed, then one sweep of up to 100,000 entries; on Linux, more than 10,000 subdirectories also leave the root partly watched |
| Server `env` table | 128 KiB in total; 128 KiB per entry (32767 characters on Windows) |
| Concurrent `subscriptions/listen` streams | 100 |
| Enclosing-symbol enrichment | 16 files (or `max_documents / 4` when `max_documents` is below 64), 30 s |
| Per-response disk read for position conversion | 4 times `max_file_size`, at most 256 MiB |
| `symbol_source` | 200 lines and 16 KiB per item; per call 64 KiB of text, 256 distinct spans and 16 MiB of document text examined; the rest is `call_budget` |
| Text arguments | `new_name`, `query` 1,000 bytes; `symbol_name` 256 bytes; `trigger` 8 bytes; line and character 1 to 1,000,000 |
| `workspace/configuration` reply to a server | 256 items and 4 MiB; more items are answered `-32602`, a larger reply `-32603` |
| Result lists | Capped per tool; `truncated: true` marks a cut |
| Stdio line | 4 MiB; see [Message size limit](transports.md#message-size-limit) |
| LSP frame from a server | Up to 10 MiB is read; 10 to 256 MiB is skipped; above 256 MiB the connection closes |

## Behavioral constraints

- **mcpls does not write your files.** Edits are returned for the client to apply.
- **Routing is by extension.** `file_patterns` cannot confine a server to a directory, and two servers that claim the same extension both receive every file with it unless `handles` separates them.
- **`file_patterns` forms.** Only `*.EXT` (with an optional `**/` prefix) and bare extensionless names such as `Makefile` are accepted. Brace expansion, character classes, `?`, dotfiles, dotted names, single files and multi-part extensions such as `*.tar.gz` are rejected at startup.
- **`workspace_symbol_search` has no document.** It asks every server that claims `workspace_symbols` or is a catch-all, and reports what each one did (see [Code Intelligence](../tools/code-intelligence.md#workspace_symbol_search)). It fails only if no server answers.
- **A configuration file replaces the built-in server list.** A file with no `[[lsp_servers]]` starts no servers.
- **Same-size restores are invisible.** A file restored with an identical size and modification time is not seen as changed; see [Troubleshooting](../guide/troubleshooting.md#results-look-stale-after-a-file-changed).
- **Position conversion can degrade** for non-UTF-16 servers ([Positions and Encodings](positions.md)).
- **Not every server supports every tool.** Use `get_tool_support`.
- **Servers see a reduced environment.** Restore variables through `env`.

## Stdio replies to requests that cannot be served

A stdio line that mcpls cannot hand to the MCP SDK is answered instead of dropped, when it is a request whose `method` and `id` could be read:

| Line | Reply |
|------|-------|
| Larger than 4 MiB | `-32600` with the request `id` |
| Not valid JSON, or nested 125 levels deep or more (the JSON recursion limit; 124 still works) | `-32700` with the request `id` |
| Cut off or broken after its `method` and a complete `id` | `-32700` with the request `id` |
| Valid JSON that is not a JSON-RPC message, or a request the SDK skips (a `notifications/*` method with an `id` whose full decode fails for another reason, for example a `params` that is not an object) | `-32600` with the request `id` |
| `id` and nothing else, or an `id` that is not an integer or a string | `-32600` without an `id` |

A `notifications/*` request with an `id` and no `params` or object `params` decodes normally, so the SDK answers it `-32601` (method not found) with the request `id`. Notifications and responses (`result` or `error`) get no reply, and mcpls never echoes the `id` of a response. A line cut off inside a string `id`, or whose `id` or `method` key uses escapes such as `"\u0069d"`, gets no reply because the id cannot be trusted. The session stays open in every case, and mcpls logs a warning at most once a minute for such lines.

## Oversized language server frames

A language server message larger than 10 MiB is not fatal. Up to 256 MiB, mcpls skips the frame in constant memory and fails only the request it answers: a tool call waiting on it returns an error, a request the server sent is answered `-32600`, and a notification is dropped. A dropped `textDocument/publishDiagnostics` marks its file `evicted` until the server publishes it again. When the file cannot be read from the frame, every file the server reported on is marked the same way, and files it never reported on read `evicted` only until the server's next write. The connection stays up and later messages are read. A frame announced above 256 MiB closes the connection, so a server that streams without end is still stopped.

While mcpls skips a frame it cannot read anything else from that server. A server that announces a large frame and then stops writing leaves its requests timing out until you call `restart_server`. The same holds for a stalled frame under 10 MiB, over a window 25 times narrower.

If a result is too large for a single frame, narrow the query (`limit`, `kind_filter`, a smaller range) rather than raising any limit; the frame limit is fixed.

## Transport constraints

- **HTTP is opt-in at build time** (`transport-http`) and absent from prebuilt binaries and the Docker image.
- **HTTP/1 only.** No HTTP/2.
- **No authentication on any transport.** Use loopback or an authenticating reverse proxy.
- **No wildcards** in the Host and Origin allowlists.

## Security constraints

- mcpls does not sandbox language servers; an allowed server runs workspace code.
- The tsserver pin does not cover version-manager shims, package runners or relative-script wrappers.
- Untrusted mode does not check interpreter arguments or launchers that choose the server from workspace files ([Untrusted-Workspace Mode](untrusted-mode.md#what-it-does-not-cover)).
- Redaction does not cover URIs, diagnostic `data` keys, or tool results such as hover text ([Diagnostics and Resources](diagnostics.md#redaction)).
- Platform notes: the Windows launch of the native TypeScript server and the Windows `USERPROFILE` replacement were verified less than the Unix paths. Where a Windows layout is covered only by unit tests, prefer explicit absolute paths.

## What's Next

For a lookup of every flag and key, go to the [Command Line and Environment](../reference/cli.md) and [Configuration Reference](../reference/config.md) pages.
