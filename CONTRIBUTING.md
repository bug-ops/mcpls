# Contributing to mcpls

Thank you for your interest in contributing to mcpls! This document provides guidelines and information for contributors.

## Code of Conduct

This project follows the [Contributor Covenant Code of Conduct](CODE_OF_CONDUCT.md). Please be respectful and constructive in all interactions. Accessibility barriers in output or documentation are welcome as issues; see [ACCESSIBILITY.md](ACCESSIBILITY.md).

## Getting Started

### Prerequisites

- Rust 1.100+ (Edition 2024)
- [cargo-nextest](https://nexte.st/) for running tests: `cargo install cargo-nextest`
- A language server for testing (e.g., rust-analyzer)

### Setting Up Development Environment

1. Fork and clone the repository:
   ```bash
   git clone https://github.com/YOUR_USERNAME/mcpls
   cd mcpls
   ```

2. Build the project:
   ```bash
   cargo build
   ```

3. Run tests:
   ```bash
   cargo nextest run --workspace --all-features
   ```

4. Run clippy:
   ```bash
   cargo clippy --all-targets --all-features --workspace -- -D warnings
   ```

### Warnings Fail the Build

`.cargo/config.toml` sets `build.warnings = "deny"`, so a local build fails on compiler and Clippy warnings, as CI does. While your work is still in progress, allow them for a single command:

```bash
cargo check --config 'build.warnings="warn"'
```

Keep both sets of quotes: Cargo rejects an unquoted `warn`. The same flag works with `cargo build`, `cargo clippy` and `cargo test`. Fix all warnings before you open a pull request.

## Development Workflow

### Claiming an Issue

Before starting work on an issue:

1. Check the issue's `assignee` field — if already assigned to someone else, please ask in a comment before opening a competing pull request.
2. For non-trivial issues, leave a comment stating your intent to work on it. This allows maintainers to coordinate effort and catch duplicate work early.
3. If a maintainer-authored fix is already in progress on the issue, their work takes precedence — coordinate with the maintainer before submitting an alternative solution.

This helps prevent duplicate effort and keeps the project organized as it grows.

### Branch Naming

- `feature/description` - New features
- `fix/description` - Bug fixes
- `docs/description` - Documentation changes
- `refactor/description` - Code refactoring

### Commit Messages

Follow conventional commit format:

```
type(scope): description

[optional body]

[optional footer]
```

Types: `feat`, `fix`, `docs`, `style`, `refactor`, `test`, `chore`

Examples:
```
feat(mcp): add get_workspace_symbols tool
fix(lsp): handle server crash gracefully
docs(readme): add pyright configuration example
```

### Pull Request Process

1. Create a feature branch from `main`
2. Make your changes with clear, focused commits
3. Run the [local checks](#local-checks)
4. Update documentation if needed
5. Submit a pull request

### Local Checks

These commands mirror CI:

```bash
cargo +nightly fmt --all -- --check
cargo clippy --all-targets --all-features --workspace -- -D warnings
python3 scripts/check-tracing-messages.py
scripts/test-check-tracing-messages.sh
cargo nextest run --workspace --all-features --lib --bins
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --all-features
cargo check -p mcpls --locked
cargo check --locked --manifest-path fuzz/Cargo.toml --all-targets
```

`fuzz/` has its own lockfile. When you change the dependencies of `mcpls-core`, refresh it with `cargo check --manifest-path fuzz/Cargo.toml --all-targets`.

CI also does the following, so avoid platform-specific assumptions:

- runs Clippy for Linux, macOS and Windows targets (add `--target <triple>` to check one locally);
- runs the tests on all three systems and checks the build with Rust 1.100;
- builds the documentation with private items (`cargo doc --no-deps --workspace --all-features --document-private-items`) and runs `cargo test --doc --workspace --all-features`.

### End-to-End Tests

Tests that need real language servers are ignored by default. CI installs rust-analyzer, Node.js 24, `typescript-language-server@6.1.0` and `typescript@6.0.3`, then runs:

```bash
rustup component add rust-analyzer rust-src
npm install --global --ignore-scripts typescript-language-server@6.1.0 typescript@6.0.3
cargo build -p mcpls
cargo nextest run --workspace --all-features --run-ignored ignored-only -E 'kind(test) and not binary(typescript_native_e2e)'
```

The native TypeScript server tests replace the global TypeScript 6 with TypeScript 7:

```bash
npm install --global --ignore-scripts typescript@7.1.2
cargo nextest run --workspace --all-features --run-ignored ignored-only -E 'binary(typescript_native_e2e)'
```

A weekly job repeats the TypeScript checks against the latest releases.

### PR Checklist

- [ ] Tests added/updated for new functionality
- [ ] Documentation updated
- [ ] CHANGELOG.md updated (for user-facing changes)
- [ ] No clippy warnings
- [ ] Code formatted with `cargo +nightly fmt`

## Project Structure

```
mcpls/
├── crates/
│   ├── mcpls-core/     # Core library (protocol translation)
│   │   ├── src/
│   │   │   ├── lsp/    # LSP client implementation
│   │   │   ├── mcp/    # MCP tool definitions
│   │   │   ├── bridge/ # Translation layer
│   │   │   ├── config/ # Configuration types
│   │   │   ├── runtime/ # Startup, shutdown, file watching
│   │   │   └── transport/ # stdio and HTTP
│   │   └── tests/
│   └── mcpls-cli/      # CLI application
├── book/               # User documentation (mdBook)
├── specs/              # Specifications
├── skills/             # Agent Skill for operating mcpls
├── fuzz/               # Fuzz targets (separate lockfile)
└── scripts/            # Install and CI scripts
```

## Coding Guidelines

### Rust Style

- Follow [Rust API Guidelines](https://rust-lang.github.io/api-guidelines/)
- Follow [Microsoft Rust Guidelines](https://microsoft.github.io/rust-guidelines/)
- Use `rustfmt` for formatting
- Address all clippy warnings

### Error Handling

- Use `thiserror` for library errors in `mcpls-core`
- Use `anyhow` for application errors in `mcpls-cli`
- Provide context with errors using `.context()` or custom messages

### Documentation

- Document all public APIs
- Include examples in doc comments where helpful
- Keep documentation up-to-date with code changes

### Testing

- Write unit tests for new functionality
- Write integration tests for LSP communication
- Use `rstest` for parameterized tests
- Aim for meaningful coverage, not just high percentages

## Architecture Decisions

Specifications and design decisions live in [`specs/`](specs/), grouped by functional block and indexed in [`specs/MOC-specs.md`](specs/MOC-specs.md). When proposing significant changes:

1. Add or update the spec for the affected block
2. Describe the context, decision, and consequences
3. Reference the spec in your PR

## Releasing

Maintainers bump the workspace `version` in the root `Cargo.toml` and the `version` fields of `server.json` (top level and the package entry) in the same change. `scripts/check-server-json-version.sh` enforces this in CI and in the release workflow before anything is published.

`scripts/check-release-bump.sh <version>` runs in the release workflow (`bump-check`) and locally (`scripts/check-release-bump.sh 0.9.2 CHANGELOG.md HEAD` before tagging; it needs full history and tags). It fails a release when the version is semver-compatible with the previous stable release by Cargo's rules (same major from 1.0, same minor within 0.x; `0.0.x` is never checked) and there is breaking evidence: a `BREAKING CHANGE:` footer or a `!` type in a commit since that release, or a `**Breaking:**` entry in the version's CHANGELOG section. Prerelease tags never serve as the previous release, a prerelease tag is checked like any other version, and every tag, prerelease included, needs its own CHANGELOG section named exactly like the version (for example `## [0.10.0-rc.1]`).

Release archives carry build-provenance attestations. The `publish-registry` job of the release workflow runs for every non-prerelease tag and publishes `server.json` to the official MCP registry through GitHub OIDC, after the crate is on crates.io, and can be re-run for the same tag.

## Getting Help

- Open an issue for bugs or feature requests
- Start a discussion for questions or ideas
- Check existing issues before creating new ones

## License

By contributing to mcpls, you agree that your contributions will be licensed under the MIT OR Apache-2.0 license.
