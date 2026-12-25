# mcpls

[![Crates.io](https://img.shields.io/crates/v/mcpls?label=mcpls)](https://crates.io/crates/mcpls)
[![docs.rs](https://img.shields.io/docsrs/mcpls-core?label=mcpls-core)](https://docs.rs/mcpls-core)
[![CI](https://img.shields.io/github/actions/workflow/status/bug-ops/mcpls/ci.yml?branch=main)](https://github.com/bug-ops/mcpls/actions)
[![codecov](https://codecov.io/gh/bug-ops/mcpls/graph/badge.svg?token=FQEDLNF2GS)](https://codecov.io/gh/bug-ops/mcpls)
[![MSRV](https://img.shields.io/badge/MSRV-1.100-blue)](https://github.com/rust-lang/rust/releases/tag/1.100.0)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue)](LICENSE-MIT)

**Give your AI coding agent a compiler's understanding of your code.**

mcpls is a bridge between the Model Context Protocol (MCP) and the Language Server Protocol (LSP). It runs the language servers for your project (rust-analyzer, pyright, gopls, and others) and exposes their type information, references, diagnostics and refactoring as 33 MCP tools, so an AI client reasons about code the way an IDE does.

```mermaid
flowchart LR
    C["AI client"] <-->|MCP| M["mcpls"] <-->|LSP| S["rust-analyzer / pyright / gopls / ..."]
```

## Documentation

The full documentation is the mcpls book: **<https://bug-ops.github.io/mcpls/>**

| Topic | Chapter |
|-------|---------|
| Upgrade from 0.10 or 0.11 | [Upgrading to 0.12](https://bug-ops.github.io/mcpls/reference/upgrading.html) |
| Install and first run | [Installation](https://bug-ops.github.io/mcpls/getting-started/installation.html) |
| Connect Claude Code or another client | [Connect an AI Client](https://bug-ops.github.io/mcpls/getting-started/connect-client.html) |
| Configure language servers | [Configuration](https://bug-ops.github.io/mcpls/guide/configuration.html) |
| All 33 tools | [Tools Overview](https://bug-ops.github.io/mcpls/tools/overview.html) |
| Something does not work | [Troubleshooting](https://bug-ops.github.io/mcpls/guide/troubleshooting.html) |
| HTTP transport and allowlists | [Transports](https://bug-ops.github.io/mcpls/advanced/transports.html) |
| Security model and untrusted workspaces | [Security and Trust](https://bug-ops.github.io/mcpls/advanced/security.html) |
| Every flag and config key | [Reference](https://bug-ops.github.io/mcpls/reference/cli.html) |

## Installation

**Linux and macOS:**

```bash
curl -fsSL https://raw.githubusercontent.com/bug-ops/mcpls/main/scripts/install.sh | sh
```

**Windows (PowerShell):**

```powershell
irm https://raw.githubusercontent.com/bug-ops/mcpls/main/scripts/install.ps1 | iex
```

Or with Cargo:

```bash
cargo install mcpls
```

Prebuilt archives for Linux, macOS and Windows (x86_64 and aarch64) with SHA256 checksums and build-provenance attestations are on [GitHub Releases](https://github.com/bug-ops/mcpls/releases/latest).

mcpls is also listed in the official [MCP Registry](https://registry.modelcontextprotocol.io/?q=mcpls) as `io.github.bug-ops/mcpls` (cargo package, stdio transport), so registry-aware clients can discover it there. The listing installs the same crate as `cargo install mcpls`.

Starting with 0.11.0, releases also publish a multi-arch container image, `ghcr.io/bug-ops/mcpls` (linux/amd64 and linux/arm64). It contains no language servers; see [Docker](https://bug-ops.github.io/mcpls/getting-started/installation.html#docker).

You also need at least one language server, for example `rustup component add rust-analyzer`. See [Installation](https://bug-ops.github.io/mcpls/getting-started/installation.html) for other methods and servers.

## Quick start

Register mcpls with Claude Code:

```bash
claude mcp add --scope user mcpls -- mcpls
```

Then ask about your code:

```text
You:    What is the return type of process_request?
Claude: [get_hover] It returns Result<Response, ApiError>.

You:    Find everywhere ApiError::Timeout is handled.
Claude: [get_references] Found 4 matches: src/handlers/api.rs:89, ...
```

Something not answering? Run `mcpls doctor` in the project to see which language servers start and what they support.

Rust projects need no configuration. Other languages and clients are covered in the [book](https://bug-ops.github.io/mcpls/getting-started/minimal-config.html).

## Features

- **Type information and documentation** at any position
- **Cross-references, definitions, implementations** across the whole workspace
- **Real diagnostics** from the compiler, not guesses, per file or counted across the workspace
- **Rename, file-rename and code-action edits** returned for the client to apply
- **Opt-in context on locations**: the enclosing symbol or its bounded source text (`context: "symbol_source"`) next to each reference, definition or implementation
- **Call and type hierarchies**, formatting, inlay hints, selection and folding ranges
- **Workspace symbol search across every language server** of a polyglot project, with each symbol tagged by its server
- **Address code by symbol name** as well as by position, and restart language servers on demand
- **Several language servers at once**, started concurrently and stopped with mcpls, with graceful degradation when one fails
- **Multi-root workspaces**: run one server per root for servers that analyze a single project, such as phpactor
- **Light on polyglot repositories**: optionally start a server on its first request and stop it when idle
- **Keeps up with changes on disk**: reports them to the language servers that ask for it (trusted workspaces)
- **stdio by default**, optional HTTP transport with Host and Origin allowlists and resource subscriptions
- **Untrusted-workspace mode** for analyzing code you do not trust
- **`mcpls doctor`** checks your language servers without an MCP client
- **Context control**: expose only the tools you need, and shorten location results to workspace-relative paths
- **Built-in tool-usage skill** served over MCP, so the assistant can learn how to combine the tools
- **Single Rust binary**, no runtime dependencies, no `unsafe` code; release archives carry build-provenance attestations

## Security

Language servers run code that comes with the workspace, and mcpls does not sandbox them. Read [SECURITY.md](SECURITY.md) and the [Security and Trust](https://bug-ops.github.io/mcpls/advanced/security.html) chapter before pointing mcpls at code you did not write.

## Agent skill

[`skills/mcpls`](skills/mcpls/) is a packaged [Agent Skill](https://agentskills.io/specification) that teaches an AI coding agent to install, configure and run mcpls. It is separate from the tool-usage skill the running server serves itself.

## Development

```bash
cargo build
cargo nextest run --workspace --all-features
```

Requires Rust 1.100 or later (edition 2024). Builds from a checkout fail on any compiler or lint warning ([`.cargo/config.toml`](.cargo/config.toml)); while work is in progress, pass `--config 'build.warnings="warn"'` to cargo. The book lives in [`book/`](book/) and is built with [mdBook](https://rust-lang.github.io/mdBook/). See [CONTRIBUTING.md](CONTRIBUTING.md).

## Community

Participation is governed by the [Code of Conduct](CODE_OF_CONDUCT.md). Accessibility of the output and documentation is described in [ACCESSIBILITY.md](ACCESSIBILITY.md).

## License

Dual-licensed under [Apache 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT) at your option.
