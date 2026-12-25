---
aliases:
  - MCP tool surface
  - Multi-server tool routing
  - ToolRouter
tags:
  - sdd
  - spec
  - mcp
  - config
  - bridge
created: 2026-08-05
status: implemented
related:
  - "[[constitution]]"
  - "[[config/001-config-discovery-and-heuristics/spec]]"
  - "[[lsp/001-lsp-server-lifecycle-and-respawn/spec]]"
---

# Feature: MCP Tool Surface and Multi-Server Request Routing

> [!info] Cross-block note
> This spec is filed under `mcp` (the tool-dispatch surface it documents is an MCP-facing
> concern), but its core data structure (`ToolRouter`/`ToolKind`/`ServerId`) physically lives in
> `crates/mcpls-core/src/config/routing.rs` — see [[config/001-config-discovery-and-heuristics/spec|config/001]]
> for the configuration layer it is built from, and [[lsp/001-lsp-server-lifecycle-and-respawn/spec|lsp/001]]
> for the server respawn mechanics FR-010 depends on.

> [!info] Metadata
> **Author**: retroactive spec, authored during the `.local/specs/` → `specs/` migration and gap
> analysis (no single originating commit/PR — this documents already-shipped, working
> functionality; the explicit per-tool routing layer specifically references #174 in its own
> source doc comment as the feature that introduced it)
> **Type**: core subsystem
> **Priority**: P1 (retroactive — reflects centrality, not an open defect)

> [!success] Resolution
> This is a retroactive spec: `crates/mcpls-core/src/mcp/server.rs` (33 `#[tool]` handlers plus
> the `resources/*` handlers), `crates/mcpls-core/src/mcp/tools.rs` (parameter schemas),
> `crates/mcpls-core/src/config/routing.rs` (`ToolRouter`, `ServerId`, `ToolKind`), and
> `crates/mcpls-core/src/bridge/translator/routing.rs` (`client_for_file`,
> `resolve_client_for_file`, path validation) already implement everything described below.
> [[mcp/002-mcp-resources-diagnostics/spec|spec mcp/002]] already covers the `resources/*` MCP surface in
> detail; this spec covers the *tool* surface (the 33 `#[tool]` handlers) and the request-routing
> layer beneath both, which spec mcp/002 references but does not itself specify.

## 1. Overview

### Problem Statement

mcpls exposes 33 MCP tools spanning navigation (hover, definition, type definition,
implementation, references), mutation-proposing operations (rename, format, code actions — all of
which return a *proposed* edit rather than writing to disk), symbol search (document and
workspace-wide), diagnostics (both pull and cache-only), call hierarchy (prepare/incoming/
outgoing as a linked trio), and cache-only introspection (server logs, server messages,
inlay hints, signature help). Each tool call must be dispatched to the correct LSP server for the
target file's detected language — but "correct server" is not always a 1:1 language→server
mapping: since #174, a single language can have *multiple* configured servers, each explicitly
claiming a disjoint subset of tools (e.g. pyright for hover/definition, a separate linter LSP for
diagnostics only), with at most one implicit catch-all server per language for whatever no server
explicitly claims.

Without an explicit routing layer, two servers configured for the same language would either
silently overwrite each other in every map keyed by server identity, or require every caller to
duplicate "which server handles this tool for this language" logic. Separately, every tool
handler needs consistent path validation (a requested file must be inside a configured workspace
root) and a consistent MCP-response shape (bridge-layer errors mapped to `McpError`), which must
not be duplicated 20 times.

### Goal

Every MCP tool call is dispatched to the single correct LSP server for its target file's language
and the specific tool being invoked (respecting explicit multi-server-per-language routing where
configured), with consistent path validation and error mapping shared across all 33 tool handlers,
and with a server that failed to spawn or crashed never silently receiving a request it cannot
serve.

### Out of Scope

- The `resources/*` (list/read/subscribe/unsubscribe) MCP surface — already
  [[mcp/002-mcp-resources-diagnostics/spec|spec mcp/002]].
- LSP server spawn/initialize/respawn mechanics themselves —
  [[lsp/001-lsp-server-lifecycle-and-respawn/spec|spec lsp/001]].
- Position/range conversion inside each handler — [[bridge/001-position-encoding-layer/spec|spec bridge/001]].
- Adding new MCP tools — this spec documents the routing/dispatch architecture the existing 33
  tools already use, not a proposal for new tools (see
  [[lsp/002-lsp317-missing-tools/spec|spec lsp/002]] for that history).

## 2. User Stories

### US-001: A tool call reaches the one server explicitly configured to handle it

AS A developer running two LSP servers for one language, each explicitly claiming a disjoint set
of tools via `handles`
I WANT each tool call routed to exactly the server that claims it, with the other server never
receiving that tool's requests
SO THAT I can split responsibilities across servers (e.g. a fast linter for diagnostics, a
full-featured server for everything else) without either server seeing requests it declined

**Acceptance criteria:**
```
GIVEN server A claims `handles = ["hover"]` and server B has no `handles` (catch-all) for the
     same language
WHEN a hover tool call arrives for a file in that language
THEN it is routed to server A

WHEN a definition tool call arrives for the same file
THEN it is routed to server B (the catch-all), since A did not claim `definition`
```

### US-002: A tool call for an unclaimed, no-catch-all combination fails clearly, not silently

AS A developer who configured a narrowly-scoped server with no catch-all sibling for its language
I WANT a tool call for a tool nobody claims to fail with a clear "no server for this tool" error
SO THAT I understand my configuration has a gap, rather than the request being silently forwarded
to a server that explicitly declined it

**Acceptance criteria:**
```
GIVEN a single server for a language, explicitly claiming only `handles = ["hover"]`
WHEN a definition tool call arrives for that language
THEN the response reports no server available for that tool/language combination, rather than
     being silently forwarded to the hover-only server
```

### US-003: A tool request for a file outside the workspace is rejected consistently

AS A mcpls operator
I WANT every one of the 33 tool handlers to reject a request for a file outside configured
workspace roots the same way
SO THAT path validation can't accidentally be skipped or duplicated inconsistently across handlers

**Acceptance criteria:**
```
GIVEN configured workspace roots that do not include /etc
WHEN any position- or file-based tool is called with file_path = "/etc/passwd"
THEN the request is rejected with the same PathOutsideWorkspace error regardless of which of the
     33 tools was called
```

## 3. Functional Requirements

| ID | Requirement | Priority |
|----|------------|----------|
| FR-001 | THE SYSTEM SHALL expose 33 MCP tools covering hover, definition, type definition, declaration, implementation, references, diagnostics (pull + cached), rename and rename pre-check (`prepare_rename`), the edits of a file rename (`get_file_rename_edits`), workspace diagnostic counts (`get_workspace_diagnostics`), completions, signature help, document symbols, workspace symbol search, format document and format range, selection ranges and folding ranges, code actions, call hierarchy (prepare/incoming/outgoing), type hierarchy (prepare/supertypes/subtypes), document highlights, inlay hints, server logs, server messages, the `get_tool_support` capability report and server restart (`restart_server`) | must |
| FR-002 | THE SYSTEM SHALL resolve, for every routable tool call, the server that should handle it via `ToolRouter`: an explicit `handles` claim wins over a language's catch-all server; if neither exists, the request fails naming the language and tool | must |
| FR-003 | THE SYSTEM SHALL reject a workspace whose applicable server configs contain two servers sharing one `ServerId` (name defaulting to `language_id`), two catch-all servers for one language, or two servers explicitly claiming the same tool for one language, at workspace-scoped validation time (`ToolRouter::from_configs`), distinct from and later than `ServerConfig::validate`'s workspace-independent checks | must |
| FR-004 | WHEN a server fails to spawn or is dropped from the registered set THE SYSTEM SHALL rebind any route pointing at it to that language's live catch-all if one exists, or drop the route entirely (reporting no server available) if not — never silently conscripting a narrowly-scoped live server outside its declared `handles` | must |
| FR-005 | FOR a workspace-wide tool with no per-file language to route by (e.g. `workspace_symbol_search`) THE SYSTEM SHALL resolve in two tiers, in config declaration order: first the first server explicitly claiming the tool, else the first catch-all server — never falling back to "the first server at all" if neither tier matches | must |
| FR-006 | THE SYSTEM SHALL resolve a file's server via its detected language first, falling back to its React base language (`.tsx`→`typescriptreact`→`typescript`, `.jsx`→`javascriptreact`→`javascript`) only if the language itself has no route, so an explicit `typescriptreact` server still wins over a `typescript` fallback when both are configured | must |
| FR-007 | THE SYSTEM SHALL validate every tool-handler's `file_path` against configured workspace roots via one shared function, used by every handler that takes a file path, rather than each handler duplicating validation logic | must |
| FR-008 | THE SYSTEM SHALL map every bridge-layer `Result<T, Error>` to the MCP tool response shape via one shared function, so error formatting stays consistent across all 33 tool handlers | must |
| FR-009 | THE SYSTEM SHALL classify the read-only tools (every tool except `restart_server`, which declares its own annotations) as read-only (`ToolAnnotations`) at the router level, once, rather than repeating an identical annotation block on every `#[tool]` attribute, since every mcpls tool is a query or a proposed-edit generator that never itself writes to disk | must |
| FR-010 | WHEN a tool call resolves to a server whose process has died THE SYSTEM SHALL attempt to respawn it (per [[lsp/001-lsp-server-lifecycle-and-respawn/spec|spec lsp/001]]) before the request is treated as failed | must |
| FR-011 | THE SYSTEM SHALL advertise `outputSchema` and return `structuredContent` (via `to_structured_tool_result`/`Json<T>` handler signatures, with an object root) for all 33 tools | must |
| FR-012 | WHEN the optional `[mcp].tool_prefix` config value is set THE SYSTEM SHALL prefix every tool's registered name with `{tool_prefix}_` at `build_tool_router` time, so a client can tell apart tools exposed by multiple concurrently running mcpls bridges; omitting it SHALL leave tool names unprefixed | must |
| FR-013 | THE `get_server_logs` `min_level` parameter SHALL be an optional lowercase `LogLevel` enum (`error`, `warning`, `info`, `log`, `debug`; the same enum types `ServerMessage.message_type` of `get_server_messages`, and the LSP `Log` message type maps to `log`, unknown types to `debug`), and any other value, including other casings, SHALL fail parameter deserialization, which MCP clients see as an `isError` tool result naming the accepted values (rmcp reports bad `tools/call` parameters that way, not as a JSON-RPC -32602 error); `Translator::handle_server_logs` takes `Option<LogLevel>`, which cannot be invalid (the server filter of FR-015 is a separate argument). The enum is inlined into the schema (`#[schemars(inline)]`), so no `$ref` or `$defs` enters any tool `inputSchema`; the optional parameter appears as `anyOf: [{oneOf: [...const values...]}, {type: null}]`, and `LogEntry.level` in the output schema is inlined the same way (#586) | must |
| FR-014 | THE `uri` field of the `Location`, `DocumentChanges` and `HierarchyItem` DTOs SHALL be held as `lsp_types::Uri`, not `String`; the serialized form and the generated JSON schema (`type: string`) are unchanged, so `tools/list` stays byte-compatible apart from the budgeted changes of [[mcp/014-tools-list-payload-size/spec\|mcp/014]] | must |
| FR-015 | THE `get_server_logs` and `get_server_messages` entries SHALL name the sending server (`server`), and both tools SHALL accept an optional `server` filter; an id that names no configured server SHALL be invalid params listing the configured ids. Entries are buffered per server (100 log entries, 50 messages), so one server cannot evict another's, and merged in arrival order. WHEN more than `limit` entries match THE SYSTEM SHALL return the newest `limit`, listed oldest first (breaking: previously the oldest) (#1011). `Translator::handle_server_logs` / `handle_server_messages` take the server filter | must |
| FR-016 | WHEN a directory is passed as `file_path` and routing fails THE SYSTEM SHALL report it as not a regular file (invalid params), and a missing path as a file error, instead of an unmapped-language error with mapping advice (#1012) | must |
| FR-017 | THE `get_workspace_diagnostics` tool SHALL send no LSP request and start no server, and SHALL report per file and in total how many published diagnostics of each severity at least as severe as `min_severity` (default `hint`) the cache holds, most errors first and then by path, listing at most `limit` files (default 50, maximum 200) with `total_files` and `truncated`; a file's counts SHALL equal those of the merged view `get_cached_diagnostics` returns at the same moment; a listed file that is gone, or was written after its oldest counted report was stored, SHALL be marked `stale: true`, unless an open document shows that only its modification time changed (the mark is conservative: it stays while an older published report is counted, which a server that publishes only changed diagnostics may never replace); `evicted: true` SHALL be set when the cache dropped diagnostics to make room; the diagnostics cache SHALL be locked per file, never for the whole listing | must |
| FR-018 | THE `get_file_rename_edits` tool SHALL send `workspace/willRenameFiles` to the server on the `Rename` route of `old_path` and return its edits in the shape of `rename_symbol`, writing and renaming nothing; `old_path` SHALL be a regular file inside the roots; `new_path` need not exist and SHALL be inside the roots, contain no `..`, and be neither a directory nor a protected path, and its file name SHALL be sent as written (its directory canonicalized); WHEN the server registered no `willRename` THE SYSTEM SHALL fail with `CapabilityNotSupported`, and WHEN none of its filters covers `old_path` (scheme `file`, not folder-only, glob match) with `RenameNotCovered` naming the path, rather than return an empty edit; every returned edit SHALL pass the containment check of `rename_symbol`; as for `rename_symbol`, a server that was loading while it answered is asked again, and the call fails with `WorkspaceIndexing` when no settled answer can be had | must |

## 4. Non-Functional Requirements

| ID | Category | Requirement |
|----|----------|-------------|
| NFR-001 | Consistency | Every tool handler must use the same path-validation and error-mapping helpers — no handler may implement its own divergent validation logic |
| NFR-002 | Extensibility | Adding a new routable MCP tool must require only adding a `ToolKind` variant (`ToolKind::ALL` follows from the list) and one `#[tool]` handler, not restructuring `ToolRouter` itself |
| NFR-003 | Diagnosability | A workspace-configuration routing conflict (duplicate `ServerId`, two catch-alls, duplicate tool claim) must be reported with enough detail (command, args, or other distinguishing fields) to identify which two `[[lsp_servers]]` entries collided, even when neither has an explicit `name` |
| NFR-004 | Determinism | `resolve_any`'s two-tier resolution (explicit claimer, then catch-all) must be deterministic across repeated calls with the same configuration — driven by config declaration order, not map iteration order |

## 5. Data Model

| Entity | Description | Key Attributes |
|--------|-------------|-----------------|
| `ToolKind` | Every routable MCP tool (excludes cache-only tools that never reach a specific server: `get_cached_diagnostics`, `get_server_logs`, `get_server_messages`) | 15 variants, `#[non_exhaustive]`, `ALL: &[Self]` (slice, not a fixed-size array — #366), `as_str()` snake_case name |
| `ServerId` | Unique routing identity of a configured server within a workspace | Wraps `String`; a server's explicit `name` if set, else its `language_id` |
| `ToolRouter` | Resolves `(language, tool)` → `ServerId` | Built via `from_configs` (post-heuristics applicable configs), rebound via `rebind_to_registered` (post-spawn registered set) |
| `NoServerReason` | Why `resolve_any` found no server for a workspace-wide tool | `NothingRegistered`, `NoClaimant`, `#[non_exhaustive]` (#366) |
| `BridgeContext` (`mcp/handlers.rs`) | Shared state every `#[tool]` handler dispatches through | `translator`, `notification_cache`, `workspace_roots`, `subscriptions`, `project_config_ignored`, `mcp` (presentation overrides) |
| `McpConfig` (`config/mod.rs`) | `[mcp]` TOML section carrying MCP-surface presentation/naming overrides | `title`, `description`, `instructions`, `tool_prefix: Option<ToolPrefix>` — `#[serde(deny_unknown_fields)]`, not `#[non_exhaustive]` (exhaustive struct-literal construction breaks whenever a field is added, e.g. `tool_prefix` in #377) |

## 6. Edge Cases and Error Handling

| Scenario | Expected Behavior |
|----------|--------------------|
| Two servers for one language, one explicit claimer + one catch-all | Explicit claim wins for its claimed tools; catch-all serves everything else for that language |
| One narrowly-scoped server, no catch-all, tool not claimed | `NoServerReason::NoClaimant` — not silently forwarded to the narrow server |
| No server registered at all for a language | `NoServerReason::NothingRegistered` |
| A workspace-wide tool (e.g. `workspace_symbol_search`) with only a narrowly-scoped server configured (no catch-all anywhere) | `resolve_any` returns `NoClaimant`, never falls back to an arbitrary configured server |
| Two `[[lsp_servers]]` entries collide on `ServerId` with neither setting `name` | Error message names both entries by `command`/`args`, not a positional index (which would usually name the wrong array position, since `from_configs` only sees the post-heuristics applicable subset) |
| A server explicitly claiming a tool fails to spawn, and a catch-all sibling is live | That tool's route rebinds to the live catch-all; a warning is logged naming the dead server and the rebind target |
| A server explicitly claiming a tool fails to spawn, no catch-all sibling | The route is dropped entirely (not rebound to some other unrelated server); that tool reports no server available for the language |
| A `.tsx` file with only a plain `typescript` server configured (no dedicated `typescriptreact` server) | Falls back to the `typescript` server via the React base-language fallback |
| A `.tsx` file with both `typescriptreact` and `typescript` servers configured | Routes to the `typescriptreact` server — the exact-match language wins over the fallback |
| A tool call for a file outside every configured workspace root | Rejected with `PathOutsideWorkspace`, identically regardless of which of the 33 tools was called |

## 7. Success Criteria

| ID | Metric | Target |
|----|--------|--------|
| SC-001 | `cargo nextest run -E 'package(mcpls-core) and (test(routing) or test(server))'` | All existing `ToolRouter` and MCP tool-handler unit/integration tests pass |
| SC-002 | A workspace configuring two servers per language across several languages, with a mix of explicit `handles` and catch-alls | Every one of the 33 tools resolves to the correct server per FR-002/FR-005/FR-006 |
| SC-003 | A deliberately conflicting config (duplicate `ServerId`, two catch-alls, or duplicate tool claim) | `ToolRouter::from_configs` rejects it with a message identifying the colliding entries |

## 8. Agent Boundaries

### Always (without asking)
- Add a `ToolKind` variant and a corresponding `#[tool]` handler together when adding a new
  routable MCP tool — never let the two drift out of sync
- Route every new file-path-taking tool handler through the shared path-validation helper
  (NFR-001)
- Preserve the "explicit claim wins over catch-all, never fall back to an arbitrary server" rule
  in any change to `resolve`/`resolve_any`

### Ask First
- Changing the React-variant fallback order (FR-006) — an explicit `typescriptreact`/
  `javascriptreact` server must continue to win over the plain-language fallback
- Adding a workspace-wide tool that needs a *different* resolution strategy than the existing
  two-tier (explicit claimer, then catch-all) approach

### Never
- Let `rebind_to_registered` conscript a narrowly-scoped live server for a tool outside its
  declared `handles` — this would silently violate that server's explicit configuration
- Duplicate path-validation or error-mapping logic inside an individual `#[tool]` handler instead
  of using the shared helpers (NFR-001)

## 9. Open Questions

None — this is a retroactive spec documenting stable, already-shipped, well-tested behavior.

## 10. See Also

- [[constitution]] — project principles
- [[MOC-specs]] — all specifications
- [[mcp/002-mcp-resources-diagnostics/spec|spec mcp/002]] — the `resources/*` MCP surface, a sibling
  concern this spec does not duplicate
- [[lsp/002-lsp317-missing-tools/spec|spec lsp/002]] — history of 4 of the 33 tools this spec documents
  (`get_signature_help`, `go_to_implementation`, `go_to_type_definition`, `get_inlay_hints`)
- [[config/001-config-discovery-and-heuristics/spec|spec config/001]] — `LspServerConfig`/`ServerId` this
  spec's `ToolRouter` is built from
- [[lsp/001-lsp-server-lifecycle-and-respawn/spec|spec lsp/001]] — respawn mechanics triggered when a
  routed-to server has crashed (FR-010)
- `crates/mcpls-core/src/mcp/server.rs` — the 33 `#[tool]` handlers, `to_tool_result`,
  `declared_tool_router`
- `crates/mcpls-core/src/mcp/tools.rs` — MCP tool parameter schemas
- `crates/mcpls-core/src/mcp/handlers.rs` — `BridgeContext`
- `crates/mcpls-core/src/config/routing.rs` — `ToolRouter`, `ServerId`, `ToolKind`
  (`#[non_exhaustive]`), `NoServerReason` (`#[non_exhaustive]`)
- `crates/mcpls-core/src/bridge/translator/routing.rs` — `client_for_file`,
  `resolve_client_for_file`, `validate_path_against_roots`
- `crates/mcpls-core/src/config/mod.rs` — `McpConfig`, `ToolPrefix` (FR-012)
- `to_structured_tool_result` in `mcp/server.rs` — maps every bridge result to `Json<T>` (`outputSchema`/`structuredContent`, FR-011)
