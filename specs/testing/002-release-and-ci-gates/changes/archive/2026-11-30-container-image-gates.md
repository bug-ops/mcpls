---
aliases:
  - Container image gates delta
tags:
  - sdd
  - delta
  - testing
  - ci
  - release
created: 2026-11-30
status: permanent
related:
  - "[[testing/002-release-and-ci-gates/spec]]"
---

# Delta: semver toolchain pin and container image (#1041, #1044, #1040)

> [!info] References
> **Spec**: [[testing/002-release-and-ci-gates/spec]]

## ADDED

| ID | Requirement | Priority |
|----|-------------|----------|
| FR-009 | WHEN the Dockerfile, the Cargo manifests or lock file, the crates, the image version check or the CI workflow change THE CI SHALL build the image without publishing it and run `scripts/check-image-version.sh`, which fails unless `--version` of the image prints the `mcpls` version of the workspace. The job is part of the CI gate (skipped counts as passing); the job uses no layer cache | must |
| FR-010 | A release SHALL build the image for `linux/amd64` and `linux/arm64` natively, in read-only jobs without a layer cache and with the builder's own provenance disabled, and check the version of each. A separate job without a source checkout SHALL publish only those checked images (checksums carried outside the artifacts), after the release assets are uploaded, as a multi-platform index tagged with the version without `v` (`+` written as `_`), whose platform images are also tagged `<version>-<arch>`. A published version SHALL NOT be replaced by different images; `latest` SHALL move only when this tag is the highest stable version tag. The index SHALL carry a build-provenance attestation, verified in the same job against the release workflow | must |
| FR-011 | THE Dockerfile base images SHALL be pinned by multi-platform digest and updated by Dependabot, with a 7-day cooldown | must |
| FR-012 | AFTER the image is published THE release workflow SHALL append a Docker section (digest pull and attestation verify commands) to the release notes, once, after the other notes, and even if crates.io publishing failed | should |

Edge cases:

| Scenario | Expected Behavior |
|----------|-------------------|
| The version is already published with the same images (job re-run) | Nothing is pushed again; `latest` moves if due |
| The version is already published with different images | The job fails before any push |
| The published version appears, or its lookup fails, after the platform push | The job fails; the version and `latest` tags are unchanged, the per-platform tags may be overwritten |
| Pre-release, or a patch of an older version line | Tagged with its version only |
| Image build or publish fails | Binary assets, crates and registry publishing are unaffected |

## MODIFIED

### FR-003

Old:

| ID | Requirement | Priority |
|----|-------------|----------|
| FR-003 | THE release workflow SHALL run `cargo semver-checks check-release -p mcpls-core` in a separate read-only `semver-check` job (it builds crates.io code) with a pinned toolchain and a pinned tool version, and `create-release` SHALL depend on it | must |

New:

| ID | Requirement | Priority |
|----|-------------|----------|
| FR-003 | THE release workflow SHALL run `cargo semver-checks check-release -p mcpls-core` in a separate read-only `semver-check` job (it builds crates.io code) with a pinned toolchain and a pinned tool version, and `create-release` SHALL depend on it. The check SHALL run on the pinned toolchain even when the repository selects another one (`RUSTUP_TOOLCHAIN`); the pin SHALL NOT be below `rust-version` | must |

## REMOVED

None.

## Deviations

- Base images are pinned by digest and updated by Dependabot, outside #1040 (approved by the user).
- Both image builds disable the builder's own provenance, so each platform stays a plain manifest (approved by the architect).
- The CI image build has no layer cache: the builder layers were 2.04 GB and the repository cache was already over its 10 GB limit (user decision).
- Saved images are verified by checksums passed as job outputs instead of by loaded image id.
- A published version is compared with the checked images before any push, and looked up again before the index is created.
- A `+` in the version is written as `_` in image tags.
