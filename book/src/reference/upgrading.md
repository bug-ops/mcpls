# Upgrading to 0.12

In this chapter you check the changes since 0.11 that can affect your setup or your client. Most installations only need the new binary. Read the sections that match how you use mcpls, and if you come from 0.10, also read [Coming from 0.10](#coming-from-010).

## Prerequisites

- A working 0.10 or 0.11 setup.

## What language servers now receive and run

0.11 sent no `rootUri` to any server. 0.12 sends a workspace root as [`rootUri`](config.md#root_uri), so servers that need one, such as phpactor, start. In a trusted workspace this changes what some servers execute. Untrusted-workspace mode still sends none unless you consent.

| Change | What to do |
|--------|------------|
| Servers get the first workspace root as `rootUri`. `typescript`, `javascript`, `typescriptreact` and `javascriptreact` entries do not | Set `root_uri = "none"` to keep the old behavior, also for a TypeScript server configured under another `language_id`. Set `root_uri = "workspace"` to opt a TypeScript entry in |
| jdtls, elixir-ls and OmniSharp load the first workspace root and may run its build files | Review [what servers run](../advanced/security.md), or set `root_uri = "none"` |
| A phpactor entry [runs one server for each matching root](config.md#one-server-per-root), up to 8, and runs the PHP code of each. Servers are named `<id>#1`, `<id>#2` when there are several | Set `root_uri = "workspace"` for a single server on the first root |
| An untrusted workspace gives a server `rootUri` only with [`--allow-root-uri`](../advanced/untrusted-mode.md#consenting-to-rooturi) | Add the flag for a server such as phpactor, and only if you accept that it runs code of the root |
| The generated `python` entry runs `ty server` when pyright is not installed and `ty` is | A config file written by 0.11 does not have it; add [`selection = "auto"`](config.md#selection) to get it |

## Clients and tool results

| Change | What to do |
|--------|------------|
| `get_hover` and the go-to tools [wait for a loading server](../advanced/lifecycle.md#requests-that-wait-for-the-load-to-settle) and fail with `-32050` if it does not finish | Retry |
| `rename_symbol`, `get_code_actions` and `get_file_rename_edits` fail with the new `-32056` when a changed open document cannot be sent to the server | Retry; if it persists, call `restart_server` |
| Every open document that changed on disk is resynchronized before requests that depend on it | Nothing; results no longer use old content |
| `workspace_symbol_search` waits for a just-started server to enumerate its project | Allow for a slower first search |
| A file that is not valid UTF-8 is refused with an invalid-params error instead of an internal error | Convert the file, or do not ask about it |
| `get_completions` items add `insert_text`, `replace_range` and `additional_edits`; the result can list `unresolved_items`. Completion `detail` is redacted and bounded | Replace `replace_range` when you apply an item, otherwise a typed `.` can appear twice |
| A `[workspace]` table without `language_extensions` keeps the 30 built-in mappings | Write `language_extensions = []` to keep none |
| Tool descriptions, error hints and instructions name only exposed tools, under your `tool_prefix` | Nothing |

## New in 0.12

- [`get_workspace_diagnostics`](../tools/diagnostics.md#get_workspace_diagnostics) counts diagnostics per file across the workspace. It also sends `didSave` for changed open documents, which starts on-save checks.
- [`get_file_rename_edits`](../tools/refactoring.md#get_file_rename_edits) returns the server's edits for a file rename.
- The [`root_uri`](config.md#root_uri) key, including `"per_root"` to run one server per workspace root.
- The [`--allow-root-uri`](cli.md#--workspace-trust-and---allow-server) flag.
- A [`ty`](config.md#selection) fallback for Python.

With `mcp.tools.enabled`, add the two new tools to the list if you want them.

## Container image, building and embedding

- The container image is now based on Debian trixie instead of bookworm. If you build an image on top of it, check the packages you install with `apt`.
- The minimum supported Rust version is still **1.100**.

These changes to the `mcpls-core` public API can stop code written for 0.11 from compiling:

| Change | What to do |
|--------|------------|
| `Translator::new()` and its setters are replaced | Use `Translator::builder()...build()`, which returns `Arc<Translator>`; the setters are on `TranslatorBuilder` |
| `Translator::is_diagnostics_route` is removed | Use `Translator::diagnostics_role` |
| `Translator::handle_server_messages` returns `ServerMessagesResult`, not a `Result` | Remove the error handling |
| `LspServerConfig` has a new field, `root_uri: RootUri` | Set it in struct literals |
| `Completion` adds `insert_text`, `replace_range` and `additional_edits`; `CompletionsResult` adds `unresolved_items` | Set them in struct literals |
| `IndentationRequest.insert_spaces` is replaced by `style: Option<IndentStyle>` | Map `true` to `Spaces`, `false` to `Tabs` |
| `OnDemandFailure` has a new variant, `NotWired` | Handle it in exhaustive matches |
| `ServerAllowlist::as_slice` is replaced by `ServerAllowlist::ids`, an iterator | Collect it if you need a list |
| `ToolKind::ALL` is an array, and `ToolKind::as_str` takes `self` | Adjust types and call sites |
| `InitFailureHint` is no longer `Copy` | Clone it, or borrow |

## Coming from 0.10

Apply the sections above, and also these changes from 0.11.

### Source builds

- The minimum supported Rust version is **1.100**.
- A build from a checkout [fails on warnings](../getting-started/installation.md#other-installation-methods).
- `mcpls-core` has more breaking API changes. The [changelog](https://github.com/bug-ops/mcpls/blob/main/CHANGELOG.md) lists each one.

### Configuration and startup

| Change | What to do |
|--------|------------|
| A `workspace.roots` entry that names a file fails the load | List directories only |
| Language servers are [told about changes on disk](../advanced/lifecycle.md#file-watching) (not rust-analyzer, and never in untrusted mode) | To keep the old behavior for a server, set `client_file_watching = "disabled"` |

### Clients and tool results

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

### HTTP transport

- A session has [one standalone GET stream](../advanced/transports.md#one-notification-stream-per-session); a newer one ends the previous one.
- A repeated `Host` or `Origin` header, and a `DELETE` for an unknown session, are [rejected](../advanced/transports.md#rejected-requests).

### Added in 0.11

[`mcpls doctor`](cli.md#doctor), [on-demand start and idle stop](../advanced/lifecycle.md#start-on-demand-and-stop-when-idle), [tool selection](config.md#tools), [workspace-relative location URIs](config.md#location_format), diagnostic [source, tags and related information](../tools/diagnostics.md#get_diagnostics), a [tool-usage skill](../tools/overview.md#the-tool-usage-skill) and a [container image](../getting-started/installation.md#docker).

## What's Next

If something behaves differently from what this page says, see [Troubleshooting](../guide/troubleshooting.md).
