# Upgrading to 0.11

In this chapter you check the changes between 0.10 and 0.11 that can affect your setup or your client. Most installations only need the new binary. Read the sections that match how you use mcpls.

## Prerequisites

- A working 0.10 setup.

## Building from source or embedding the library

- The minimum supported Rust version is now **1.100**.
- A build from a checkout [fails on warnings](../getting-started/installation.md#other-installation-methods).
- `mcpls-core` has breaking API changes. The [changelog](https://github.com/bug-ops/mcpls/blob/main/CHANGELOG.md) lists each one.

## Configuration and startup

| Change | What to do |
|--------|------------|
| A `workspace.roots` entry that names a file fails the load | List directories only |
| Language servers are [told about changes on disk](../advanced/lifecycle.md#file-watching) (not rust-analyzer, and never in untrusted mode) | To keep the old behavior for a server, set `client_file_watching = "disabled"` |

## Clients and tool results

| Change | What to do |
|--------|------------|
| [`rename_symbol`](../tools/refactoring.md#rename_symbol) and code actions can return create, rename and delete entries in the ordered `changes` list | Handle entries tagged with `kind`, and apply them in order |
| `unsupported_file_operation` is gone from `dropped`, and `shadowed_by_changes` is now `shadowed` | Rename the keys you read |
| Edits on a workspace root, its ancestors or inside `.git` are refused | Check `dropped` before applying |
| [`format_document`](../tools/diagnostics.md#format_document) and `format_range` without options keep the file's indentation | Pass `tab_size` and `insert_spaces` to force a style |
| [`get_server_logs`](../tools/server-control.md#get_server_logs) and `get_server_messages` return the newest `limit` entries, oldest first | Do not assume the first entries are the oldest ones the server sent |
| Rename right after startup [waits for the project to load](../advanced/lifecycle.md#requests-that-wait-for-the-load-to-settle); references and hierarchy walks report `indexing_in_progress` | Retry when the flag is set or on `-32050` |
| pyright reports unused, unreachable and deprecated code as `hint` diagnostics | Filter on `severity` if you want problems only |
| [Resource URIs](../advanced/diagnostics.md#diagnostics-as-mcp-resources) percent-encode reserved characters | Compare URIs in that form |
| `prompts/list` and `completion/complete` answer `-32601` | Do not call them |

## HTTP transport

- A session has [one standalone GET stream](../advanced/transports.md#one-notification-stream-per-session); a newer one ends the previous one.
- A repeated `Host` or `Origin` header, and a `DELETE` for an unknown session, are [rejected](../advanced/transports.md#rejected-requests).

## New in 0.11

- [`mcpls doctor`](cli.md#doctor) checks your servers without an MCP client.
- [On-demand start and idle stop](../advanced/lifecycle.md#start-on-demand-and-stop-when-idle) per server.
- [Tool selection](config.md#tools) and [workspace-relative location URIs](config.md#location_format).
- Diagnostics carry [source, tags and related information](../tools/diagnostics.md#get_diagnostics).
- A [tool-usage skill](../tools/overview.md#the-tool-usage-skill) served to the client.
- A [container image](../getting-started/installation.md#docker).

## What's Next

If something behaves differently from what this page says, see [Troubleshooting](../guide/troubleshooting.md).
