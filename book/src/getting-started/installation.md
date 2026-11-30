# Installation

In this chapter you install the `mcpls` binary and at least one language server. Both are required: mcpls is the bridge, and the language server does the analysis.

## Prerequisites

- A project in a language that has a language server, such as Rust, Python, TypeScript, Go or C/C++.
- A terminal. Building from source needs Rust 1.100 or later.

## Install mcpls

The installer scripts detect your platform, download the matching release archive, verify its SHA256 checksum and install `mcpls` into a per-user directory. They need no `sudo` or administrator rights.

**Linux and macOS** (installs to `~/.local/bin`):

```bash
curl -fsSL https://raw.githubusercontent.com/bug-ops/mcpls/main/scripts/install.sh | sh
```

**Windows (PowerShell)** (installs to `$HOME\.local\bin`):

```powershell
irm https://raw.githubusercontent.com/bug-ops/mcpls/main/scripts/install.ps1 | iex
```

On Linux and macOS, `MCPLS_INSTALL_DIR` changes the target directory and `MCPLS_VERSION` selects a release tag such as `v0.11.0` instead of the latest.

Verify the install:

```bash
mcpls --version
```

The command prints the version. If your shell reports `command not found`, add the install directory to `PATH` (see [Troubleshooting](../guide/troubleshooting.md#command-not-found-mcpls)).

## Other installation methods

**Cargo**:

```bash
cargo install mcpls
```

**From source**:

```bash
git clone https://github.com/bug-ops/mcpls
cd mcpls
cargo install --path crates/mcpls-cli
```

A build from a checkout treats every compiler and lint warning as an error, because the repository's `.cargo/config.toml` sets `build.warnings = "deny"`. If a toolchain newer than the one you tested reports a new warning and stops the build, relax the setting for that run:

```bash
cargo install --path crates/mcpls-cli --config 'build.warnings="warn"'
```

`cargo install mcpls` from crates.io does not read that file.

**MCP Registry.** mcpls is described by a `server.json` manifest for the official MCP registry under the name `io.github.bug-ops/mcpls`. The registry package is the crates.io crate, so registry-aware clients install it with `cargo install mcpls` and start the `mcpls` binary over stdio. The manifest sets no arguments or environment variables; language servers still have to be installed separately.

**Manual download.** Download the archive for your platform from [GitHub Releases](https://github.com/bug-ops/mcpls/releases/latest). Each archive has a `.sha256` file next to it and a build-provenance attestation. The checksum comes from the same build as the archive, so prefer the attestation:

```bash
gh attestation verify mcpls-x86_64-unknown-linux-gnu.tar.gz --repo bug-ops/mcpls
```

| Platform | Architecture | Archive |
|----------|--------------|---------|
| Linux | x86_64 | `mcpls-x86_64-unknown-linux-gnu.tar.gz` |
| Linux | aarch64 | `mcpls-aarch64-unknown-linux-gnu.tar.gz` |
| macOS | Intel | `mcpls-x86_64-apple-darwin.tar.gz` |
| macOS | Apple Silicon | `mcpls-aarch64-apple-darwin.tar.gz` |
| Windows | x86_64 | `mcpls-x86_64-pc-windows-msvc.zip` |
| Windows | ARM64 | `mcpls-aarch64-pc-windows-msvc.zip` |

### Docker

Releases after 0.10.0 publish `ghcr.io/bug-ops/mcpls` for `linux/amd64` and `linux/arm64`; 0.10.0 and earlier have no image. The `latest` tag moves only when the highest stable version tag in git publishes its image. If the release of that tag fails, `latest` stays on an earlier image, even when an older version line is released afterwards. Each release, including a pre-release, is also tagged with its version without the `v` prefix.

The image carries a build-provenance attestation. Replace `<version>` with the release you use:

```bash
gh attestation verify oci://ghcr.io/bug-ops/mcpls:<version> \
  --repo bug-ops/mcpls \
  --signer-workflow bug-ops/mcpls/.github/workflows/release.yml
```

The image runs mcpls over stdio and reads its configuration from `/etc/mcpls/mcpls.toml`. Run the same `<version>` you verified:

```bash
docker run -i --rm \
  -v "$(pwd)/mcpls.toml:/etc/mcpls/mcpls.toml:ro" \
  -v "$(pwd):/workspace:ro" \
  ghcr.io/bug-ops/mcpls:<version>
```

The image contains no language servers, so extend it with the servers you need and list `/workspace` in `workspace.roots`.

> **Note:** The HTTP transport is an optional build feature, not part of the prebuilt binaries or the Docker image. See [Transports](../advanced/transports.md#enabling-the-http-transport) to build it.

## Install a language server

mcpls starts language servers; it does not ship them. Install the one for your language, and make sure its executable is on your `PATH`:

| Language | Install | Executable |
|----------|---------|------------|
| Rust | `rustup component add rust-analyzer` | `rust-analyzer` |
| Python | `npm install -g pyright` | `pyright-langserver` |
| TypeScript, JavaScript | `npm install -g typescript-language-server typescript@6` | `typescript-language-server` |
| Go | `go install golang.org/x/tools/gopls@latest` | `gopls` |
| C, C++ | `apt install clangd` or `brew install llvm` | `clangd` |
| Zig | install `zls` from your package manager | `zls` |

At least one language server must be available. If one fails to start, mcpls keeps running with the others. More languages and details are in [Language Servers](../guide/language-servers.md).

## Check your setup

From your project directory, run:

```bash
mcpls doctor
```

It starts the language servers that apply to the project and prints a JSON report. `"verdict": "healthy"` means no server it started failed to initialize. If one failed, its `error` says why. The [`doctor` reference](../reference/cli.md#doctor) explains every field.

## What's Next

Next, [connect mcpls to an AI client](connect-client.md) so the assistant can call its tools.
