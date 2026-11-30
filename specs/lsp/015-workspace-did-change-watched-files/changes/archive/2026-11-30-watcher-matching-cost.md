---
aliases:
  - Watcher matching cost delta
tags:
  - sdd
  - delta
  - lsp-bridge
  - file-watching
created: 2026-11-30
status: permanent
related:
  - "[[lsp/015-workspace-did-change-watched-files/spec]]"
---

# Delta: matching cost of watched-file registrations (#1051)

> [!info] References
> **Spec**: [[lsp/015-workspace-did-change-watched-files/spec]]

## ADDED

| ID | Category | Requirement |
|----|----------|-------------|
| NFR-012 | Matching cost | Each registration is compiled once and reused until replaced, outside the lock that readers of the registry take. Changes are matched against an immutable snapshot, installed before a register or unregister request is answered and before delivery is signalled, on the blocking pool, with relative bases found by looking up the ancestors of the changed path, so the cost does not grow with the number of bases (#1051) |

## MODIFIED

### FR-029

Old:

| ID | Requirement | Priority |
|----|-------------|----------|
| FR-029 | PER connection: 64 registrations, 512 watchers, 1,024 B per glob, 256 B per registration id. An over-bound registration is truncated and answered normally, and undecodable parameters are answered `-32602`. A relative pattern whose base is outside the workspace roots never matches, and a glob that does not compile is skipped. Globs use literal separators and are case-insensitive on macOS and Windows | must |

New:

| ID | Requirement | Priority |
|----|-------------|----------|
| FR-029 | PER connection: 64 registrations, 512 watchers, 1,024 B per glob, 256 B per registration id. An over-bound registration is truncated and answered normally, and undecodable parameters are answered `-32602`. A relative pattern whose base is outside the workspace roots never matches, and a glob that does not compile is skipped. Per request at most 1,024 watchers are parsed; past it the registration is truncated. A registration whose globs do not compile together is matched watcher by watcher. Globs use literal separators and are case-insensitive on macOS and Windows | must |

## REMOVED

None.

## Deviations

- The per-request limit of 1,024 parsed watchers was not planned; it was added to bound parse memory and CPU (approved by the architect).
- Watchers are parsed only when there is room for them, under the mutation mutex, instead of all before any lock.
