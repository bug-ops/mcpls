# mcpls

[![Crates.io](https://img.shields.io/crates/v/mcpls)](https://crates.io/crates/mcpls)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue)](https://github.com/bug-ops/mcpls/blob/main/LICENSE-MIT)

**Give your AI agent a compiler's eye.**

The mcpls command-line tool bridges the Model Context Protocol (MCP) and the Language Server Protocol (LSP). It runs the language servers for your project and exposes their type information, references, diagnostics and refactoring to an AI client as 33 MCP tools. One binary, any language, no runtime dependencies.

Documentation: <https://bug-ops.github.io/mcpls/>

MCP Registry name: `mcp-name: io.github.bug-ops/mcpls`

## Installation

```bash
cargo install mcpls
```

Prebuilt binaries, installer scripts and the `ghcr.io/bug-ops/mcpls` container image (from 0.11.0) are described in the [installation chapter](https://bug-ops.github.io/mcpls/getting-started/installation.html). You also need at least one language server, such as rust-analyzer.

> [!IMPORTANT]
> Building with `cargo install` needs Rust 1.100 or later.

> [!NOTE]
> Upgrading from 0.10 or 0.11? Read [Upgrading to 0.12](https://bug-ops.github.io/mcpls/reference/upgrading.html): some tool results and defaults changed, including what language servers may run.

## Usage

Register mcpls with your client, which launches it over stdio. For Claude Code:

```bash
claude mcp add --scope user mcpls -- mcpls
```

Other invocations:

```bash
mcpls --config ./mcpls.toml     # use a specific configuration file
mcpls --log-level debug         # verbose logs on standard error
mcpls doctor                    # check the language servers, print a JSON report
mcpls --help                    # every option
```

Rust projects work with no configuration. For other languages, see [Minimal Configuration](https://bug-ops.github.io/mcpls/getting-started/minimal-config.html).

## Features

- 33 tools: hover, definition, references, diagnostics, rename (including file create, rename and delete operations), code actions, call and type hierarchies, selection and folding ranges, and more
- Workspace-wide diagnostic counts and the server's edits for a file rename
- One server per workspace root (`root_uri = "per_root"`, the default for phpactor); a `ty` fallback when pyright is not installed
- Symbol-name addressing, `restart_server` and `get_tool_support`, which reports per-server support and indexing status for fanned-out tools
- `workspace_symbol_search` fans out to every eligible language server and tags each symbol with its server; `get_completions` returns at most 100 ranked items
- Location tools accept `context: "enclosing_symbol"` or `"symbol_source"` to attach the enclosing symbol or its bounded source text
- Several language servers at once, started concurrently and stopped with mcpls, with graceful degradation
- Optional on-demand start and idle stop per server, and file-change reports to servers that register watchers (trusted workspaces)
- stdio transport by default; optional HTTP transport behind the `transport-http` feature
- Untrusted-workspace mode (`--workspace-trust untrusted`) for code you do not trust
- Optional tool selection (`mcp.tools`) and workspace-relative location results (`mcp.location_format`)
- A tool-usage skill served to the client over MCP
- Diagnostics resources (`lsp-diagnostics://`) update on disk edits for subscribed clients, files whose `publishDiagnostics` was dropped read `evicted` instead of stale, and cancelled calls cancel the language server request

## Learn more

- [Command line and environment reference](https://bug-ops.github.io/mcpls/reference/cli.html)
- [Configuration reference](https://bug-ops.github.io/mcpls/reference/config.html)
- [Tools overview](https://bug-ops.github.io/mcpls/tools/overview.html)
- [Security and trust](https://bug-ops.github.io/mcpls/advanced/security.html)
- [Troubleshooting](https://bug-ops.github.io/mcpls/guide/troubleshooting.html)

## License

Dual-licensed under [Apache 2.0](https://github.com/bug-ops/mcpls/blob/main/LICENSE-APACHE) or [MIT](https://github.com/bug-ops/mcpls/blob/main/LICENSE-MIT).
