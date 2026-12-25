---
aliases:
  - Release and CI gates
  - Release bump check
tags:
  - sdd
  - spec
  - testing
  - ci
  - release
created: 2026-11-15
status: implemented
related:
  - "[[constitution]]"
---

# Feature: Release version and CI hygiene gates

> [!info] Metadata
> **Type**: enhancement (retroactive)
> **Priority**: P3
> **Issues**: #905, #904 (shipped in #908, #923, #920); #1014; #1041, #1044, #1040; #1097, #1099, #1146; #1090, #1139, #1163, #1164

> [!warning] Verified only by a release
> The release workflow runs on a tag, so FR-003 (toolchain selection), FR-010 and FR-012 have not run on
> GitHub yet; the image push scripts were exercised against a local registry. After the first publish
> the registry package has to be made public by hand.

## 1. Overview

### Problem Statement

A release tag could carry breaking changes under a Cargo-compatible version, public API breaks were
not checked against the published crate, and tracing messages and lint suppressions drifted. The
container image was neither built in CI nor published.

### Goal

CI and the release workflow fail on those defects before a tag is published, and a release publishes
a checked and attested container image.

### Out of Scope

- Changing what counts as a breaking change in the changelog or commit conventions.

## 2. Functional Requirements

| ID | Requirement | Priority |
|----|-------------|----------|
| FR-001 | THE release workflow SHALL run `scripts/check-release-bump.sh <version>` in a read-only `bump-check` job (full history) and `create-release` SHALL depend on it | must |
| FR-002 | THE script SHALL fail when the tag version is Cargo-compatible with the previous stable tag (same leftmost non-zero component; `0.0.x` is never compatible) and the release has breaking evidence: a `**Breaking:**` line in the version's changelog section, a `!` Conventional Commits subject, or a `BREAKING CHANGE:` footer between the base and the tag. It SHALL also fail when the changelog has no `## [<version>]` section, exit 2 on a malformed version or arguments, and skip pre-release tags as a base | must |
| FR-003 | THE release workflow SHALL run `cargo semver-checks check-release -p mcpls-core` in a separate read-only `semver-check` job (it builds crates.io code) with a pinned toolchain and a pinned tool version, and `create-release` SHALL depend on it. The check SHALL run on the pinned toolchain even when the repository selects another one (`RUSTUP_TOOLCHAIN`); the pin SHALL NOT be below `rust-version` | must |
| FR-004 | THE script SHALL have a self-test, `scripts/test-check-release-bump.sh`, run in CI and shellchecked | must |
| FR-005 | CI SHALL run `scripts/check-tracing-messages.py`, which rejects a production `trace!`/`debug!`/`info!`/`warn!`/`error!`/`event!` whose message is not a constant literal (values belong in structured fields; test modules are exempt), and `scripts/test-check-tracing-messages.sh` as its self-test | must |
| FR-006 | LINT suppressions SHALL be `#[expect(.., reason = ..)]`, with `clippy::allow_attributes` enabled so a stale suppression fails the build, and the workspace SHALL deny the cargo lint `unused_dependencies` | must |
| FR-007 | A weekly and manually dispatchable job (not a required check) SHALL run `cargo update` for the workspace and the fuzz crate, then build and test the workspace with all features and check the fuzz crate, so a newer compatible dependency release that breaks the build is found (#1014, #954). No 0.10.x patch release was published for #954 (#1024, closed); its fix ships with 0.11.0 | must |
| FR-008 | THE test suite SHALL fail on an unbounded repetition of the position-conversion pass (test-only work counters) and on a changed set of declared client capabilities (#1014) | must |
| FR-009 | WHEN the Dockerfile, the Cargo manifests or lock file, the crates, the image version check or the CI workflow change THE CI SHALL build the image without publishing it and run `scripts/check-image-version.sh`, which fails unless `--version` of the image prints the `mcpls` version of the workspace. The job is part of the CI gate (skipped counts as passing); the job uses no layer cache | must |
| FR-010 | A release SHALL build the image for `linux/amd64` and `linux/arm64` natively, in read-only jobs without a layer cache and with the builder's own provenance disabled, and check the version of each. A separate job without a source checkout SHALL publish only those checked images (checksums carried outside the artifacts), after the release assets are uploaded, as a multi-platform index tagged with the version without `v` (`+` written as `_`), whose platform images are also tagged `<version>-<arch>`. A published version SHALL NOT be replaced by different images; `latest` SHALL move only when this tag is the highest stable version tag. The index SHALL carry a build-provenance attestation, verified in the same job against the release workflow | must |
| FR-011 | THE Dockerfile base images SHALL be pinned by multi-platform digest and updated by Dependabot, with a 7-day cooldown | must |
| FR-012 | AFTER the image is published THE release workflow SHALL append a Docker section (digest pull and attestation verify commands) to the release notes, once, after the other notes, and even if crates.io publishing failed | should |
| FR-013 | CI SHALL run clippy with warnings denied for `x86_64-unknown-linux-gnu`, `aarch64-apple-darwin` and `x86_64-pc-windows-msvc`, so platform-specific code is linted (#1097) | must |
| FR-014 | A weekly and manually dispatchable job (not a required check) SHALL install the latest `typescript-language-server` with `typescript@6` and run the `typescript_workspace_folders` test, so an upstream release that takes tsserver from `workspaceFolders` is noticed (#1146). It SHALL then install the latest `typescript` and run the `typescript_native_e2e` tests, so a change in what the native `tsc` reports is noticed (#1163) | must |
| FR-015 | CI SHALL build the workspace documentation with private items and warnings denied, in addition to the public builds, so a broken link on a private item fails (#1099) | must |
| FR-016 | THE e2e CI job SHALL run the ignored tests against a real, version-pinned `typescript-language-server` with TypeScript 6, then replace TypeScript with a pinned 7.x release and run the `typescript_native_e2e` tests against the native `tsc` (#1139, #1164) | must |
| FR-017 | `cargo-deny` SHALL ban the `ring` crate, which has no post-quantum key exchange, and CI SHALL run it for the workspace and the fuzz crate (#1090) | must |

## 3. Non-Functional Requirements

| ID | Category | Requirement |
|----|----------|-------------|
| NFR-001 | Security | Jobs that build or run third-party code have no write token; GitHub Actions are pinned to a commit SHA |
| NFR-002 | Portability | The scripts are POSIX `sh` (the tracing checker is Python 3) |

## 4. Edge Cases and Error Handling

| Scenario | Expected Behavior |
|----------|-------------------|
| First release (no base tag) | Not compared; passes |
| Tag `0.9.1` to `0.9.2` with a `feat!` commit | Fails, naming the commits |
| Tag `0.9.1` to `0.10.0` with breaking commits | Passes |
| The version is already published with the same images (job re-run) | Nothing is pushed again; `latest` moves if due |
| The version is already published with different images | The job fails before any push |
| The published version appears, or its lookup fails, after the platform push | The job fails; the version and `latest` tags are unchanged, the per-platform tags may be overwritten |
| Pre-release, or a patch of an older version line | Tagged with its version only |
| Image build or publish fails | Binary assets, crates and registry publishing are unaffected |

## 5. See Also

- [[constitution]] — project principles
- [[MOC-specs]] — all specifications
- Code: `.github/workflows/release.yml`, `.github/workflows/ci.yml`, `.github/dependabot.yml`, `Dockerfile`, `scripts/check-release-bump.sh`, `scripts/check-tracing-messages.py`, `scripts/check-image-version.sh`
