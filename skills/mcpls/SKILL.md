---
name: mcpls
description: >-
  Install, configure, and run the mcpls CLI — a Rust binary bridging MCP to LSP that gives
  an agent compiler-grade code intelligence (hover, definitions, references, diagnostics,
  rename). Use when setting up or registering mcpls as an MCP server, writing or debugging
  an mcpls.toml, choosing CLI flags or MCPLS_* environment variables, or diagnosing why
  mcpls or one of its language servers fails to start.
license: MIT OR Apache-2.0
compatibility: >-
  Wraps the `mcpls` Rust binary (Rust 1.100+ / edition 2024 to build from source). Requires at
  least one LSP server on PATH (rust-analyzer, pyright, gopls, clangd, …). HTTP transport
  requires building with the non-default `transport-http` feature.
metadata:
  repository: "https://github.com/bug-ops/mcpls"
  docs: "https://bug-ops.github.io/mcpls/"
---

# mcpls

## Purpose

mcpls is a single Rust binary that bridges the Model Context Protocol (MCP) to the
Language Server Protocol (LSP). It spawns and speaks LSP to real language servers
(rust-analyzer, pyright, gopls, clangd, …) and exposes their capabilities to an AI
agent as 33 MCP tools — hover, go-to-definition, references, diagnostics, rename (with
`prepare_rename`), completions, symbols, formatting (document and range), call and type
hierarchy, document highlights, a `get_tool_support` report of which tools work for which
languages, and more.

Secrets configured for a server (secret-named `env` values, flags and options) are replaced by
`[redacted:NAME]` markers in the display text of tool results. This is partial: edits, URIs,
identifiers and command arguments are returned unmodified.

This skill covers operating the **binary**: installing it, choosing CLI flags and
environment variables, registering it with an MCP client, and writing `mcpls.toml`.
It does not enumerate the 33 MCP tools themselves or their parameters — for that, see
[Tools Reference](https://bug-ops.github.io/mcpls/tools/overview.html).
If the bridge is configured with `mcp.tool_prefix`, every tool name listed there gains
that prefix (`{tool_prefix}_{tool}`).

## Prerequisites

mcpls does not implement language analysis itself — it forwards to a real LSP server
that must already be installed and on `PATH` (e.g. `rust-analyzer`, `pyright-langserver`,
`gopls`, `clangd`, `typescript-language-server`). mcpls runs multiple LSP servers
concurrently, and one failing to start does not affect the others (graceful
degradation) — but a language with no server configured, or whose server isn't on
`PATH`, simply has no code intelligence available for it.

See [Language Server Setup](https://bug-ops.github.io/mcpls/guide/language-servers.html)
for per-language install commands.

## Installation

**From crates.io (recommended):**

```bash
cargo install mcpls
```

**Pre-built binaries:** download the archive for your platform from
[GitHub Releases](https://github.com/bug-ops/mcpls/releases), extract it, and move
the `mcpls` binary onto your `PATH`. See
[Pre-Built Binaries](https://bug-ops.github.io/mcpls/getting-started/installation.html)
for per-platform archive names. Each archive ships with a `.sha256` sidecar; verify
before extracting:

```bash
curl -LO https://github.com/bug-ops/mcpls/releases/latest/download/mcpls-<target>.tar.gz
curl -LO https://github.com/bug-ops/mcpls/releases/latest/download/mcpls-<target>.tar.gz.sha256
shasum -a 256 -c mcpls-<target>.tar.gz.sha256
```

**From source (this repository):**

```bash
cargo install --path crates/mcpls-cli
```

This builds only the default feature set — no HTTP transport (see below). To build
with HTTP transport support, add `--features transport-http`.

**Verify:**

```bash
mcpls --version
```

## CLI Reference

Each mcpls-specific option below accepts an equivalent `MCPLS_*` environment
variable; the flag takes precedence when both are set. `--version`/`--help` have
no environment variable equivalent.

| Flag | Short | Env var | Default | Notes |
|---|---|---|---|---|
| `--config <FILE>` | `-c` | `MCPLS_CONFIG` | auto-detect | Always trusted, even a *relative* path set via the env var — naming a path is treated as consent, so this bypasses the project-config trust gate entirely (see [Config trust model](#config-trust-model)). Hard-errors at startup if the file doesn't exist — unlike auto-detection, it never falls back to defaults. |
| `--trust-project-config` | — | `MCPLS_TRUST_PROJECT_CONFIG` | `false` | See [Config trust model](#config-trust-model) below. The env var accepts `1`/`0`, `true`/`false`, `yes`/`no`, `y`/`n`, and `on`/`off` (case-insensitive); any other value is a startup parse error. |
| `--workspace-trust <MODE>` | — | — | `trusted` | `untrusted` starts only the servers named with `--allow-server` and refuses a config file or server executable inside the workspace; conflicts with `--trust-project-config`. Not a sandbox. |
| `--allow-server <ID>` | — | — | none | Repeatable; the server's `name`, else its `language_id`. Requires `--workspace-trust untrusted`. |
| `--allow-root-uri <ID>` | — | — | none | Repeatable; also give this allowed server `rootUri` when its entry asks for one. Consent to run code of the root (phpactor runs PHP of it). A `typescript-language-server` given one needs a `tsserver` pinned outside the workspace. |
| `--log-level <LEVEL>` | `-l` | `MCPLS_LOG` | `info` | A level (`trace`, `debug`, `info`, `warn`, `error`, `off`) or comma-separated `target=level` directives, e.g. `info,mcpls_core=debug`. A bare word must be a level; an invalid value is a startup error. |
| `--log-json` | — | `MCPLS_LOG_JSON` | `false` | Output logs in JSON format for structured logging. The env var accepts `1`/`0`, `true`/`false`, `yes`/`no`, `y`/`n`, and `on`/`off` (case-insensitive). |
| `--listen <ADDR>` | — | `MCPLS_LISTEN` | unset | HTTP transport bind address (e.g. `127.0.0.1:3000`). Only exists when built with `--features transport-http` — see [HTTP transport caveats](#registering-with-an-mcp-client). |
| `--http-path <PATH>` | — | `MCPLS_HTTP_PATH` | `/mcp` | URL path the MCP service mounts at. Must start with `/`, must not be `/`, and may use only ASCII letters, digits and `-._~` per segment; an invalid value exits with code 2 before any server starts, even without `--listen`. Only used with `--listen`; same `transport-http` feature gate. HTTP requests carrying an `Origin` other than a loopback origin on the bound port or one listed with `--http-allowed-origin` get `403`. |
| `--http-allowed-origin <ORIGIN>` | — | `MCPLS_HTTP_ALLOWED_ORIGINS` | none | Extra browser origin (`http(s)://host[:port]`, repeatable or comma-separated) accepted besides loopback origins on the bound port. The request's `Host` must be allowed too (`--http-allowed-host`). |
| `--http-allowed-host <HOST>` | — | `MCPLS_HTTP_ALLOWED_HOSTS` | none | Extra `Host` header value (`host[:port]`, no wildcards, repeatable or comma-separated) accepted besides `localhost`, `127.0.0.1`, `::1` and the bound IP address; without a port any port matches; ports 80, 443 and 0 are rejected (clients omit the default ports). Needed when reaching mcpls by name or when bound to `0.0.0.0`. |

Plus standard `--version` / `--help`.

The only subcommand is `doctor`. `mcpls doctor` checks the setup without an MCP client: it
starts every server a normal run would, shuts it down again and prints a JSON report on
stdout (`verdict`, and per server its applicability, executable, `initialize` outcome and
tool coverage). It exits `1` when an admitted server fails to initialize. Options go before
the subcommand (`mcpls --config mcpls.toml doctor`). It runs the servers, so for code you do
not trust add `--workspace-trust untrusted`.

## Registering with an MCP client

**stdio (default, works with any build):**

```json
{
  "mcpServers": {
    "mcpls": {
      "command": "mcpls",
      "args": []
    }
  }
}
```

**Per-project, trusting that project's `mcpls.toml`:**

```json
{
  "mcpServers": {
    "mcpls": {
      "command": "mcpls",
      "args": ["--trust-project-config"]
    }
  }
}
```

Only pass `--trust-project-config` for repositories you trust — see
[Config trust model](#config-trust-model). Prefer the `args` form above (scoped to
this one client config entry) over `MCPLS_TRUST_PROJECT_CONFIG=true` in a shell
profile or `.envrc` — the env var is a blanket grant for every `mcpls` process
launched in that shell, including future untrusted checkouts.

**HTTP transport:** requires a binary built with `--features transport-http`
(`cargo install mcpls --features transport-http`, or the equivalent `cargo install
--path` form). This asymmetry matters when diagnosing startup failures:

- On a build **without** the feature, passing `--listen` on the command line is a
  startup **parse error** (`unexpected argument '--listen'`) — clap doesn't know the
  flag exists.
- On that same build, setting `MCPLS_LISTEN`/`MCPLS_HTTP_PATH` as environment
  variables produces **no error at all** — the fields they'd bind to are compiled
  out, so mcpls silently ignores them and serves stdio as usual.

If mcpls appears to ignore `MCPLS_LISTEN`, or `--listen` errors as unrecognized, the
binary was built without `transport-http` — reinstall with the feature enabled.

## Configuration

### Search order and paths

mcpls resolves configuration in this order; the first match wins:

1. `--config <FILE>` / `$MCPLS_CONFIG` — an explicit path is always trusted and
   loaded via a strict path that hard-errors if the file is missing (it never falls
   back or creates a default).
2. `./mcpls.toml` in the current directory — only loaded when trusted (see below).
3. The platform user-config path (table below).
4. Built-in defaults (covers 30 languages out of the box).

| Platform | Path |
|---|---|
| Linux | `$XDG_CONFIG_HOME/mcpls/mcpls.toml`, else `~/.config/mcpls/mcpls.toml` |
| macOS | `~/Library/Application Support/mcpls/mcpls.toml` |
| Windows | `%APPDATA%\mcpls\mcpls.toml` |

`~/.config/mcpls/mcpls.toml` is **not** read on macOS — only
`~/Library/Application Support/mcpls/mcpls.toml` is.

**First run writes a default config.** If auto-detection (tiers 2–4 above) finds no
existing file, mcpls writes one to the platform path in the table, populated with all
30 default language mappings, and continues running. If the write fails (e.g.
read-only filesystem), it degrades gracefully to in-memory defaults with a warning —
it does not crash. This auto-create behavior only applies to auto-detection; passing
`--config <path>` explicitly never creates a file, it only reads one.

### Config trust model

A project-local `./mcpls.toml` can set the `command`/`args` mcpls spawns as an LSP
server — so honoring one automatically from an unfamiliar checkout would be arbitrary
code execution. mcpls therefore **ignores** a discovered `./mcpls.toml` by default.
Pass `--trust-project-config` (or `MCPLS_TRUST_PROJECT_CONFIG=true`) only for
repositories you trust. Note that the env var grants trust process-wide, not
per-project — setting it in a shell profile trusts every `mcpls` invocation that
shell ever launches, not just the one project you meant to trust.

Trusting the config is not trusting the workspace: language servers run workspace code
(build scripts, procedural macros, tsconfig plugins) and mcpls does not sandbox them, so
analyze an untrusted checkout only inside a container or disposable VM. For the TypeScript
server, mcpls pins `tsserver` to the one bundled with `typescript-language-server` on npm symlink
and `.cmd`/`.ps1` shim installs, pnpm global installs and `node`/`nodejs`/`bun` (also versioned, such as
`node22`) running an absolute `cli.mjs`; Volta, asdf, mise and `npx`/`bunx`/`deno npm:` launchers are not covered, and
`initialization_options.tsserver.path` overrides the pin. TypeScript 7 ships no `tsserver`, so the server needs `typescript@6` next to it (or
configure `tsc --lsp --stdio` explicitly). See [SECURITY.md](https://github.com/bug-ops/mcpls/blob/main/SECURITY.md).

When a project config is found but ignored, mcpls does not just log a `tracing::warn!`
to stderr (which a stdio-based agent typically can't see) — it also appends a NOTE to
the `instructions` field of the MCP `initialize` response (`ServerInfo.instructions`,
populated by `McplsServer::get_info`). **Check the server instructions surfaced at
connection time**: if you see a note about an ignored project config, the file wasn't
malicious-by-default — it just needs an explicit trust decision.

The rest of `instructions` is not guaranteed to be mcpls's built-in capability
blurb: a configured `[mcp].instructions` (see [Configuration
Reference](https://bug-ops.github.io/mcpls/reference/config.html#mcp))
**replaces** that text entirely. Read whatever `instructions` actually contains at
connection time rather than assuming the built-in wording — the ignored-config NOTE
above is still appended after it regardless.

### Starter config

A minimal `mcpls.toml` — expand per-language via
[Configuration Reference](https://bug-ops.github.io/mcpls/reference/config.html):

A `[workspace]` table is deliberately omitted here: `roots` defaults to `[]`, which
already auto-resolves to the current directory. Setting `roots` alone keeps the 30
built-in `language_extensions` mappings; supplying any mapping replaces them (see
[`language_extensions`](references/configuration.md#workspace-fields)).

```toml
[[lsp_servers]]
language_id = "rust"
command = "rust-analyzer"
args = []
file_patterns = ["**/*.rs"]
name = "rust-analyzer"
timeout_seconds = 30
request_timeout_seconds = 30

[[lsp_servers]]
language_id = "python"
command = "pyright-langserver"
args = ["--stdio"]
file_patterns = ["**/*.py"]
name = "pyright"
timeout_seconds = 30
request_timeout_seconds = 30
```

For the full field reference (`handles` routing, `initialization_options`, `env`
allowlist, heuristics), see
[references/configuration.md](references/configuration.md).

## Task recipes

| Goal | How |
|---|---|
| Add support for a new language | Add a `[[lsp_servers]]` entry with `language_id`, `command`, `file_patterns`. See [Multi-Language Configuration](https://bug-ops.github.io/mcpls/guide/language-servers.html#monorepos). |
| Route specific tools to a specialized server | Set `handles` on each `[[lsp_servers]]` entry to claim only the tools that server should serve; see `handles` in [references/configuration.md](references/configuration.md). |
| Fix a slow/timing-out LSP request | Raise that server's `request_timeout_seconds` (per-request) and/or `timeout_seconds` (handshake) in `mcpls.toml`. |
| Handle a "still initializing" error on a large project | This is `Error::ServerInitializing` — the server is up but hasn't finished its `initialize` handshake (common with rust-analyzer on a large repo). It returns immediately, it does not time out, so raising `request_timeout_seconds` does nothing here. Wait and retry the call instead. |
| Run one server per workspace root | Set `root_uri = "per_root"` on the entry (the default for phpactor); see `root_uri` in [references/configuration.md](references/configuration.md). |
| Python without pyright | Install `ty`; the generated `python` entry (`selection = "auto"`) then runs `ty server`. |
| Handle `-32050` or `-32056` | Both are retryable: the server is still loading, or could not be told about a file changed on disk. If `-32056` persists, call `restart_server`. |
| Debug why mcpls won't start | Run with `--log-level debug` (or `trace`) and inspect stderr; see [Troubleshooting](https://bug-ops.github.io/mcpls/guide/troubleshooting.html#read-the-logs-first). |
| Use a trusted project's own `mcpls.toml` | Pass `--trust-project-config` — see [Config trust model](#config-trust-model). |

## Troubleshooting

For symptom-driven debugging, see
[Troubleshooting Guide](https://bug-ops.github.io/mcpls/guide/troubleshooting.html):

- ["command not found: mcpls"](https://bug-ops.github.io/mcpls/guide/troubleshooting.html#command-not-found-mcpls) — `PATH` doesn't include Cargo's bin directory.
- [mcpls not showing up in an MCP client](https://bug-ops.github.io/mcpls/guide/troubleshooting.html#mcpls-does-not-appear-in-the-client) — verify the client config points at an absolute binary path.
- ["LSP server not available for file type"](https://bug-ops.github.io/mcpls/guide/troubleshooting.html#lsp-server-not-available-for-file-type) — no `[[lsp_servers]]` entry matches the file's extension.
- ["Configuration file not found" / unexpected config used](https://bug-ops.github.io/mcpls/guide/troubleshooting.html#configuration-file-not-found-or-the-wrong-one-is-used) — check the [search order and paths](#search-order-and-paths) above first.
- [High memory or CPU usage](https://bug-ops.github.io/mcpls/guide/troubleshooting.html#queries-are-slow-or-time-out) — usually an over-broad `workspace.roots` or too many configured servers.

## Further reference

[references/configuration.md](references/configuration.md) — full `mcpls.toml` schema
tables (`[workspace]` fields, `[[lsp_servers]]` fields, the `handles` routing map, the
`env` allowlist), for cases the starter config above doesn't cover.
