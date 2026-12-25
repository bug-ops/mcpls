# Command Line and Environment

In this chapter you find every command-line flag of the `mcpls` binary and its environment variable. The flags are the same ones `mcpls --help` prints. Options marked HTTP exist only in builds with the `transport-http` feature ([enabling it](../advanced/transports.md#enabling-the-http-transport)).

## Usage

```bash
mcpls [OPTIONS]
mcpls [OPTIONS] doctor
```

Without a subcommand mcpls serves MCP; with no options at all it does so over stdio using the discovered configuration. The only subcommand is [`doctor`](#doctor).

## Options

| Flag | Environment variable | Default | Description |
|------|----------------------|---------|-------------|
| `-c`, `--config <FILE>` | `MCPLS_CONFIG` | discovered | Path to the configuration file. A named path is always trusted |
| `--trust-project-config` | `MCPLS_TRUST_PROJECT_CONFIG` | off | Load a `./mcpls.toml` found in the current directory |
| `--workspace-trust <MODE>` | none | `trusted` | `trusted` or `untrusted`; command line only |
| `--allow-server <ID>` | none | none | Server to start in untrusted mode; repeatable; command line only |
| `--allow-root-uri <ID>` | none | none | Allowed server that is also given `rootUri` in untrusted mode; repeatable; command line only |
| `-l`, `--log-level <LEVEL>` | `MCPLS_LOG` | `info` | A level or comma-separated `target=level` directives |
| `--log-json` | `MCPLS_LOG_JSON` | off | Output logs as JSON lines. Without it, text logs are coloured only when standard error is a terminal and `NO_COLOR` is unset or empty |
| `--listen <ADDR>` (HTTP) | `MCPLS_LISTEN` | none | Serve Streamable HTTP on this address instead of stdio |
| `--http-path <PATH>` (HTTP) | `MCPLS_HTTP_PATH` | `/mcp` | URL path the service is mounted at |
| `--http-stream-liveness <MODE>` (HTTP) | `MCPLS_HTTP_STREAM_LIVENESS` | `probe` | `probe` or `off` |
| `--http-allowed-origin <ORIGIN>` (HTTP) | `MCPLS_HTTP_ALLOWED_ORIGINS` | none | Extra browser origin; repeatable or comma-separated |
| `--http-allowed-host <HOST>` (HTTP) | `MCPLS_HTTP_ALLOWED_HOSTS` | none | Extra `Host` value; repeatable or comma-separated |
| `-h`, `--help` | none | | Print help |
| `-V`, `--version` | none | | Print the version |

Boolean values (`MCPLS_TRUST_PROJECT_CONFIG`, `MCPLS_LOG_JSON`) accept `1`/`0`, `true`/`false`, `yes`/`no`, `y`/`n` and `on`/`off`, in any case. Any other value, including an empty string, is a startup error.

## Details

### `--config`

Without it, mcpls searches in order for `$MCPLS_CONFIG`, a trusted `./mcpls.toml`, and the platform user config:

| Platform | Location |
|----------|----------|
| Linux | `$XDG_CONFIG_HOME/mcpls/mcpls.toml`, else `~/.config/mcpls/mcpls.toml` |
| macOS | `~/Library/Application Support/mcpls/mcpls.toml` |
| Windows | `%APPDATA%\mcpls\mcpls.toml` |

If none exists, mcpls writes a default file in the user config directory (not in untrusted mode) and continues with the built-in servers.

### `--trust-project-config`

A `mcpls.toml` in the current directory can name the program mcpls runs, so it is ignored unless you pass this flag. It is a grant for the whole process. See [Security and Trust](../advanced/security.md).

### `--workspace-trust` and `--allow-server`

With `untrusted`, only the servers named by `--allow-server` start, and the executable, configuration and environment checks apply. `--allow-root-uri` additionally gives an allowed server `rootUri`, when its entry asks for one; [this is consent to run code of the root](../advanced/untrusted-mode.md#consenting-to-rooturi). `--allow-server` or `--allow-root-uri` without `untrusted` is a usage error, as are `--allow-root-uri` for a server `--allow-server` does not name and combining `untrusted` with `--trust-project-config`. See [Untrusted-Workspace Mode](../advanced/untrusted-mode.md).

### `--log-level`

Accepts `trace`, `debug`, `info`, `warn`, `error` and `off`, in any case, or directives such as `info,mcpls_core=debug`. A bare word must be a level: `mcpls_core` alone is rejected, write `mcpls_core=trace`. An unknown level is rejected at startup. Logs go to standard error.

### `--listen` and the HTTP options

See [Transports](../advanced/transports.md) for the behavior, limits and the Host and Origin rules. Every invalid value of an HTTP option is a usage error with exit code 2. `--http-path` is validated even when `--listen` is not given.

## `doctor`

Use `mcpls doctor` to find out why a language does not work before you involve an MCP client. It starts every server a normal run would start, in the current workspace, waits until each has initialized or failed, shuts them down and prints a JSON report. It starts [on-demand servers](../advanced/lifecycle.md#start-on-demand-and-stop-when-idle) too, and it neither watches files nor stops idle servers:

```bash
mcpls doctor
```

Options go **before** the subcommand, and mean what they mean in a normal run:

```bash
mcpls --config mcpls.toml --workspace-trust untrusted --allow-server rust doctor
```

Here is a shortened report for a workspace where the Rust server works, the configured Python command does not exist, and a Go server has no project marker:

```json
{
  "verdict": "unhealthy",
  "servers": [
    {
      "id": "rust",
      "language": "rust",
      "applicability": "admitted",
      "executable": "/home/me/.cargo/bin/rust-analyzer",
      "initialize": {
        "outcome": "succeeded",
        "coverage": {
          "languages": [
            {
              "language": "rust",
              "tools": [
                { "tool": "hover", "status": "supported" },
                { "tool": "type_hierarchy", "status": "capability_not_advertised", "capability": "typeHierarchyProvider" }
              ]
            }
          ],
          "workspace_symbols": { "status": "supported" }
        }
      }
    },
    {
      "id": "python",
      "language": "python",
      "applicability": "admitted",
      "executable": null,
      "initialize": { "outcome": "failed", "error": "failed to spawn LSP server 'no-such-server': ..." }
    },
    { "id": "go", "language": "go", "applicability": "not_applicable" }
  ]
}
```

| Field | Values |
|-------|--------|
| `verdict` | `unhealthy` if and only if an admitted server failed to initialize, else `healthy` |
| `applicability` | `admitted` (started), `refused` by untrusted mode (with `reason`), or `not_applicable` (no project marker found) |
| `executable` | The file mcpls runs, or `null` when none was found |
| `initialize.outcome` | `succeeded` (with `coverage`) or `failed` (with `error`, secrets redacted) |
| `coverage` | The tools routed to this server, following the same routing as [`get_tool_support`](../tools/server-control.md#get_tool_support) |
| `tool` | A routing name, as used in [`handles`](../reference/config.md#handles) |
| `status` | `supported`, `push_only` (diagnostics from the push cache) or `capability_not_advertised` |

Keep in mind:

- A `healthy` verdict does not mean every language is covered: refused and not applicable servers do not count against it. Read `applicability`.
- `doctor` runs the servers, so they run workspace code as in a normal run. For code you do not trust, add `--workspace-trust untrusted`; a refused server is never started.
- Each server's wait is bounded by its `timeout_seconds`. `doctor` does not wait for indexing.
- The report goes to standard output, logs to standard error. An invalid configuration produces an error and no report.

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | Clean shutdown, or a healthy `doctor` verdict |
| `1` | A startup or runtime error, logged before exit, or an unhealthy `doctor` verdict |
| `2` | A command-line usage error |
| `101` | mcpls panicked; language servers are still reaped |

## What's Next

For the file format, see the [Configuration Reference](config.md).
