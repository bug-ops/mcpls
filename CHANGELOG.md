# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Security

- A phpactor entry starts one server per matching workspace root (up to 8) and runs the PHP code of each, where v0.11.0 sent no `rootUri` and phpactor did not start; `root_uri = "workspace"` keeps one server on the first root (#1144, #1156).
- Require `serde_json` 1.0.157 or later to address RUSTSEC-2026-0649, RUSTSEC-2026-0650, and RUSTSEC-2026-0659. Refresh both lockfiles to replace the yanked Serde 1.0.229 packages with 1.0.230.

### Added

- `root_uri = "per_root"` runs one server per matching workspace root, at most 8, and is the default for phpactor entries (#1144, #1156).
- `--allow-root-uri <id>` sends `rootUri` to an allowed server in an untrusted workspace; a TypeScript server needs a tsserver outside the workspace (#1145, #1156).
- An auto-selected pyright entry, the default for Python, runs `ty server` when pyright is not installed and `ty` is on `PATH`, and `ty.toml` marks a Python project; untrusted mode sets `TY_UV=off` (#1077, #1156).
- `get_workspace_diagnostics` reports per-file diagnostic counts for the whole workspace (#981, #1156).
- `get_file_rename_edits` returns the server's edits for a file rename (#982, #1156).
- An ignored test against the real typescript-language-server, run by the CI e2e job, checks that `workspaceFolders` alone do not run the workspace tsserver (#1139, #1147).
- `[[lsp_servers]]` key `root_uri` (`"workspace"` or `"none"`); TypeScript and JavaScript entries default to `"none"` (#1132, #1147).
- `get_completions` items carry `insert_text` and `additional_edits`, the result lists `unresolved_items`, and the first five items without documentation are resolved for `detail`, `documentation` and additional edits (#1006, #989, #1075).
- `get_completions` items carry an optional `replace_range`, so a dot completion from typescript-language-server no longer inserts a second dot (#1091, #1095).
- Linux file-watch scenarios (event kinds, deep chains, unreadable subtrees, stop and re-register during a sweep) run in the unit tests (#1094, #1095).

### Changed

- **Breaking:** `FileDiagnosticCounts` gains `stale`, `ToolKind::ALL` is an array, `ToolKind::as_str` takes `self`, and `Translator::handle_server_messages` no longer returns a `Result` (#1162, #1159, #1160, #1179).
- **Breaking:** hover and go-to tools wait for a loading server and can fail with `-32050` (#1151, #1179).
- **Breaking:** `rename_symbol`, `get_code_actions` and `get_file_rename_edits` can fail with the retryable `-32056` when a changed open document cannot be resynced (#1161, #1179).
- The Docker image builds and runs on Debian trixie (#1165, #1179).
- CI runs a TypeScript 7 native server and typescript-language-server 6, and the release and book tools are updated (#1164, #1166, #1179).
- Internal cleanups: typed planning and registration states, shared definitions, and `tokio-util` `AbortOnDrop` (#1158, #1159, #1160, #1167, #1179).
- **Breaking:** `RootUri` gains the variant `PerRoot`, the new default for phpactor entries (#1144, #1156).
- **Breaking:** `ServerAllowlist::as_slice` is replaced by `ServerAllowlist::ids`, an iterator (#1145, #1156).
- **Breaking:** `InitFailureHint` is no longer `Copy`, and `RootUriWithheldUntrusted` names the server entry (#1145, #1156).
- CI lints Linux, macOS and Windows targets, checks private intra-doc links, and tests the latest typescript-language-server weekly; a flaky log-capture test is fixed (#1096, #1097, #1099, #1146, #1156).
- **Breaking:** servers get `rootUri` by default, except `typescript`, `javascript`, `typescriptreact` and `javascriptreact` entries (any letter case), which opt in with `root_uri = "workspace"`; set `root_uri = "none"` on a TypeScript server configured under another `language_id` (#1140, #1147).
- mcpls warns when a server without workspace folder support is given more than one workspace root (#1133, #1147).
- A failed `initialize` in an untrusted workspace says that `rootUri` was withheld (`InitFailureHint::RootUriWithheldUntrusted`) (#1135, #1147).
- Servers that take their project from `rootUri` (jdtls, elixir-ls, OmniSharp) load the first workspace root and may run its build files (#1132).
- **Breaking:** the public `LspServerConfig` gains `root_uri` (#1132).
- **Breaking:** `Translator::new()` is replaced by `Translator::builder().build()`, which returns `Arc<Translator>`; setters moved to `TranslatorBuilder`, and an unwired on-demand start fails with `OnDemandFailure::NotWired` (#1082, #1095).
- **Breaking:** the public `Completion` gains `replace_range` (#1091, #1095).
- **Breaking:** `IndentationRequest.insert_spaces` is replaced by `style: Option<IndentStyle>`; the MCP wire format is unchanged (#1085, #1095).
- `cargo-deny` bans `ring`, and the lockfiles take the compatible rmcp, jiff and http fixes (#1090, #1076, #1095).
- A server's watcher registrations compile off the message loop and are answered after their snapshot is installed, and relative bases match in linear time (#1089, #1095).
- Before a server starts, recently modified files are fingerprinted so its first sweep does not resend unchanged files (#1049, #1095).
- The file-watch engine keeps stopped, failed and watching as one typed state and builds sweep plans through per-cause constructors (#1079, #1080, #1087, #1095).
- `IndexingTracker` and `LoadWindow` share one progress token book, config entries are addressed through `EntryIndex`, and deadline arithmetic, drop guards and sample helpers are shared (#1081, #1083, #1084, #1085, #1086, #1095).
- **Breaking:** `Translator::is_diagnostics_route` is removed; use `Translator::diagnostics_role` (#965, #1075).
- **Breaking:** the public `Completion` gains `insert_text` and `additional_edits`, and `CompletionsResult` gains `unresolved_items` (#1006, #989, #1075).
- Completion `detail` is redacted and bounded like documentation and shares the per-call budget (#1022, #1075).
- Tool descriptions, error hints, the skill and the default instructions name only exposed tools, under the configured prefix (#1036, #1075).
- Servers that register together share one walk of a root, and each hears of changes since its own registration (#1053, #1075).
- A very large appearing directory is reported once, and all its subdirectories are watched before listing (#1054, #1075).
- The `ServerStatus` schema description no longer suggests `restart_server` for an unavailable route (#1075).

### Fixed

- `get_references` without the declaration keeps imports, re-exports and implementations on TypeScript 7.1 (#1163, #1179).
- Open documents edited on disk are resynced before requests that depend on them, so renames and references no longer use old content (#1161, #1179).
- `get_workspace_diagnostics` resyncs changed documents and marks outdated entries `stale` (#1162, #1179).
- `workspace_symbol_search` waits for a just-started server to enumerate its project (#1169, #1179).
- Hover and go-to right after startup no longer return a premature answer (#1151, #1179).
- The first request after `restart_server` no longer waits about 30 s (#1152, #1179).
- A failed file sweep is queued again (#1157, #1179).
- Files that are not valid UTF-8 fail with an invalid-params error naming the limitation instead of an internal I/O error (#985, #1156).
- On macOS a fully watched root is swept every 5 minutes, so a change that FSEvents loses silently still reaches language servers (#1143, #1156).
- File watching keeps unreadable directories across a stop, so changes made in them are reported once readable (#1098, #1156).
- Process-level file watching and on-demand start tests run on Windows (#1069, #1156).
- tsserver pin warnings rule out a workspace tsserver only for a server installed outside the workspace that gets no `rootUri`, and name `root_uri = "none"` when it gets one (#1137, #1147).
- File watching tests run first and alone under nextest and wait longer for late OS events, and the spec states that the ordering covers only delivered events (#1141, #1134, #1147).
- `initialize` sends the first workspace root as `rootUri`, so servers without workspace folder support, such as phpactor, start; untrusted workspaces send none (#1132).
- On Linux, file watching stops its enumeration on request, retries and reports directories it could not watch, no longer loses files in a quickly created deep chain, and no longer counts an unreadable subtree as a complete sweep (#1078, #1092, #1093, #1088, #1095).
- Stopping watchers keeps queued recovery sweeps, and a deletion made while a server's first sweep was stopped is told to it after it registers again (#1073, #1074, #1095).
- A `[workspace]` table without `language_extensions` keeps the 30 built-in mappings (#1067, #1075).
- Push diagnostics published under a percent-encoded or differently cased spelling of a file are returned through its canonical path (#1072, #1075).
- An atomic save of a never-reported file is delivered as changed to watchers without the create kind (#1058, #1075).
- A server that registers again hears of deletions made while it had no watchers and another server watched (#1056, #1075).
- On Linux, a server that registers again no longer receives the whole session's modifications, and a stopped first sweep is run again or owed to the next one (#1055, #1075).
- `get_references` without the declaration no longer waits for the definition after a references error, and waits for it at most as long as the references took (#1052, #1075).
- Requests that mcpls sends with a progress token no longer extend the load window or reach the diagnostics pump (#1023, #1075).
- Resource subscriptions on a share addressed as `localhost` receive `resources/updated` (#1047, #1075).
- HTTP `skills/get` URI bounding leaves bodies that rmcp rejects unchanged (#1050, #1075).
- Diagnostics with tags, rule links or related information keep the cheap cache size estimate (#1031, #1075).
- Internal: respawn and restart use tokio time, hierarchy items share one conversion, and file-watching and lifecycle tests poll to a deadline (#966, #963, #1032, #1068, #1059, #1030, #1075).
- `mcpls-core` passes clippy 1.101, which rejected two existing expressions (#1138, #1142).

## [0.11.0] - 2026-11-30

### Security

- Server-proposed edits on a workspace root or its ancestors, or inside `.git`, are refused (#971, #1027).
- The HTTP transport rejects repeated `Host`/`Origin` headers, disallowed absolute-form authorities and `DELETE` of unknown sessions (#1010, #1027).
- Name-addressed calls and non-UTF-16 position conversion no longer cost quadratic CPU on long lines (#974, #994, #1027).
- Unix lifeline helpers search the server's `PATH` after system directories, so untrusted mode's sanitized `PATH` covers them (#1001, #1027).

### Added

- `mcpls doctor` reports as JSON whether configured language servers resolve, start and support the tools (#976, #1037).
- `[[lsp_servers]]` options `start = "on_demand"` and `idle_stop_seconds` start servers on first use and stop idle ones (#975, #1061).
- Language servers receive `workspace/didChangeWatchedFiles` (not rust-analyzer by default, never in untrusted mode); `client_file_watching` overrides it (#889, #1061).
- `[mcp] tools` enables or disables tools by name, and `[mcp] location_format = "relative"` returns root-relative URIs (#977, #995, #1037).
- Diagnostics carry `source`, `tags`, `code_description_href` and related information (#979, #1037).
- Result fields: `indexing_in_progress` on references and hierarchies, `kind_filtered_out` on symbol search, `not_started` routes in `get_tool_support` (#970, #1002, #1019, #1027, #1037).
- `get_server_logs` and `get_server_messages` name the sending server, accept `server` and buffer per server (#1011, #1027).
- A tool-usage skill (Skills extension), a diagnostics resource template and a one-hour `ttlMs` on `tools/list` and `server/discover` (#980, #988, #993, #1027, #1037).
- `NotificationCache::forget_file` (#1000, #1027).
- Releases publish an attested multi-arch `ghcr.io/bug-ops/mcpls` image (#1040, #1044, #1062).
- A weekly CI job builds and tests against a freshly resolved lockfile (#1014, #1027).

### Changed

- **Breaking:** the minimum supported Rust version is 1.100 (#968, #1045).
- **Breaking:** `rename_symbol` and code actions return create, rename and delete file operations; `changes` is `Vec<WorkspaceChange>`, `unsupported_file_operation` is removed and `shadowed_by_changes` is renamed `shadowed` (#971, #1027).
- **Breaking:** the HTTP transport keeps one standalone GET stream per session; a newer one ends the previous one (#1008, #1027).
- **Breaking:** formatting without options keeps the file's indentation; `tab_size` and `insert_spaces` are `Option` and format handlers take `IndentationRequest` (#1007, #1027).
- **Breaking:** `get_server_logs` and `get_server_messages` return the newest `limit` entries, oldest first (#1011, #1027).
- **Breaking:** resource URIs are percent-encoded as the template expands; clients comparing URIs as strings must use that form (#988, #1027).
- **Breaking:** a workspace root that names a regular file is rejected at load (#1003, #1027).
- **Breaking:** public API fields: `LspServerConfig`, `LocationsResult`, `Diagnostic`, `McpConfig`, `LogEntry` and `ServerMessage` gain fields, the last two use `jiff::Timestamp`, and `Location.uri` is `LocationUri` (#889, #944, #975, #977, #979, #995, #1011, #1027, #1037, #1061).
- **Breaking:** public API signatures: reference and hierarchy handlers return `Indexed<..>`, `diagnostics_from_cache_entry` takes workspace roots, log accessors take a server filter, `ToolRouter` lookups take `&LanguageId`, and `Utf16Column::at_byte` is removed (#957, #977, #994, #1011, #1019, #1027, #1037).
- **Breaking:** public enums: error and reason enums are `#[non_exhaustive]`, `ResourceUriError` variants are reworked, and `NotStartedReason` and `BackgroundTask` gain variants (#956, #958, #962, #975, #1037, #1061).
- **Breaking:** a panic in blocking work is re-raised instead of returned as an error (#956, #1037).
- `workspace_symbol_search` ranks in-workspace and exact-name matches before applying `limit` (#1004, #1037).
- `get_completions` and `get_signature_help` bound documentation and report `truncated` (#998, #1027).
- Tool descriptions are shorter, and the added diagnostic tag support makes pyright report unused, unreachable and deprecated code as `hint` diagnostics (#979, #980, #1037).
- `prompts/list` and `completion/complete` answer `-32601` since the rmcp 3.11 update (#992, #1027).
- Cargo builds from a checkout deny warnings via `.cargo/config.toml` (#941, #1045).
- Dependencies: `rmcp` 3.12, `process-wrap` 11, `rstest` 0.29; `notify` and `globset` added, `jiff` replaces `chrono` (#889, #944, #959, #960, #961, #1027, #1061).

### Fixed

- Rename, references and hierarchy requests wait for or retry across server loading instead of returning partial results, including pyright enumeration (#972, #1016, #1017, #1018, #1028, #1027, #1037, #1061).
- TypeScript: call hierarchy works with `typescript-language-server`, and TypeScript 7 `get_references` without the declaration omits every declaration but keeps imports, re-exports and implementations (#969, #973, #1029, #1027, #1037, #1061).
- `get_code_actions` sends overlapping diagnostics, restoring TypeScript and clangd quick fixes (#1005, #1027).
- Deleted or moved files are closed in language servers and their resource subscribers are notified (#1000, #1027).
- Network-share files receive subscription updates, and unreadable UNC files are no longer listed (#1020, #1034, #1037, #1061).
- Symbol names, enclosing-symbol resolution, ambiguity candidates and invalid-URI errors in results are bounded (#978, #983, #1021, #1033, #1027, #1037, #1061).
- Error reporting: `prepare_rename` TypeScript rejections, directory `file_path` and name addressing of locals (#1009, #1012, #1013, #1027).
- `resources/list` pagination no longer duplicates or skips entries (#955, #1027).
- `serverInfo.description` describes the server, and text logs omit ANSI colours without a terminal or with `NO_COLOR` (#990, #999, #1027).
- Filtering file changes against large watcher registrations is fast and runs off the async workers (#1051, #1062).
- The Docker image contains the real `mcpls` binary (#1039, #1045).
- Build and CI: `mcpls-core` builds against `rmcp` 3.12, the release semver gate uses its pinned toolchain, `cargo deny` passes and a flaky process-tree test is fixed (#942, #943, #945, #954, #1027, #1037, #1041, #1062).

## [0.10.0] - 2026-11-15

### Added

- `context: "symbol_source"` on `get_references`, `get_definition`, `go_to_implementation`, `go_to_type_definition` and `go_to_declaration` adds each item's bounded source text, picks the innermost of overlapping sibling symbols and spends at most a 16 MiB scan budget per call (later items report `call_budget`) (#909, #923, #927, #931, #936).
- The release workflow runs `cargo semver-checks` and `scripts/check-release-bump.sh`, and fails a Cargo-compatible bump that carries breaking changes (#879, #905, #908, #923).
- CI rejects interpolated `tracing` messages via `scripts/check-tracing-messages.py` (#904, #915, #920).

### Changed

- **Breaking:** `get_server_logs` and `get_server_messages` share one five-level `LogLevel` (`error`, `warning`, `info`, `log`, `debug`): LSP `Log` entries read `log`, `min_level` accepts `log`, LSP `Debug` and custom show-message types read `debug`, and `bridge::MessageType` is removed (#934, #937).
- **Breaking:** `Location`, `DocumentChanges` and `HierarchyItem` hold `uri` as `lsp_types::Uri`; JSON output is unchanged (#935, #937).
- **Breaking:** `Position2D` is non-zero (`NonZeroU32`), ordered and has private fields (use `from_mcp`, `line()`, `character()`); `lsp_character` returns `Utf16Column`, `Position::lsp_line()` returns `LspLine`, `DocumentTracker::line_text` takes `LspLine`, and a zero line or character nested in a range or hierarchy item fails with serde's error text instead of `must be >= 1` (#882, #913, #908, #923).
- **Breaking:** `ContextualLocation` is now `Contextual<NavigationLocation>` (`.inner.uri` becomes `.inner.location.uri`), and the `context` parameter of the location tools is `LocationContext` (#909, #923).
- **Breaking:** `BoundedUri::new` is replaced by `TryFrom<Uri>` (error `UriTooLong`), `BoundedUri::into_uri` is removed, `BoundedPublish::uri()` returns `&BoundedUri`, and `LspNotification::PublishDiagnostics` carries `DecodedPublish` (#881, #885, #908).
- **Breaking:** `handle_workspace_symbol` takes a bounded `WorkspaceQuery`, and an over-long query fails with a -32602 error naming `query` (#930, #936).
- **Breaking:** `Error::InvalidToolParams` is replaced by `InvalidTextField`, `InvalidKindFilter` and `NotFileUri`, and `KindFilterInput::into_known` returns `InvalidKindFilter` (#932, #936).
- **Breaking:** `SourceOutcome`, `SourceSkipReason`, `LocationContext` and `FoldingKind` are `#[non_exhaustive]`, and `ServerColumn`, `LabelOffsets` and the `Excerpt*` types are crate-private (#919, #923, #933, #936).
- **Breaking:** `DroppedEdits` gains an `invalid_path` field and is `#[non_exhaustive]`; `workspace_edit` reports over-long path components under `dropped.invalid_path` instead of `out_of_workspace` (#916, #920).
- `tools/list` size budget raised to 145,000 B total and 9,500 B per tool for `symbol_source` and closed-enum schemas (#909, #919, #923, #934, #937).
- Update `rmcp` to 3.10, `toml` to 1.2, `nix` to 0.32 and `process-wrap` to 10.0, and refresh lockfile patch versions (#925, #937).
- Lint hygiene: the `unused_dependencies` workspace lint is `deny`, and suppressions are `#[expect]` with `clippy::allow_attributes` enabled (#904, #926, #937).
- Internal: `NormalizedLocation` owns link targets, `bridge/encoding.rs` owns column scanning with `ServerColumn` offsets and a typed `OffsetError`, `error.rs` is split into submodules, and the diagnostics cap uses a shared `util::json_len` (#883, #912, #914, #921, #924, #928, #929, #936).

### Fixed

- Panic payloads are escaped and bounded where caught and logged through `PanicMessage`, and a process-wide panic hook in `mcpls` logs one bounded line instead of the raw payload (#907, #911, #918, #920, #922, #923, #924, #933, #936).
- Published-URI resolution treats NUL bytes, symlink loops, permission-denied paths and invalid filenames (e.g. `ENAMETOOLONG`) as permanent refusals, so they no longer delay a server's other diagnostics (#890, #908, #910, #920).
- `workspace/configuration` replies are capped at 256 items and 4 MiB, and the first undecodable-LSP-message warning no longer claims other messages were dropped (#887, #906, #908, #917, #920).
- The `resources/updated` delivery task of a session is restarted after a panic, and a closed doorbell logs one warning per session (#880, #908).
- `get_tool_support` lists every `Capability` spelling as an `enum` in its output schema and omits `languages` on workspace routes (#888, #908, #919, #923).
- Clippy 1.100 lints (`empty_enums`, `map_unwrap_or`) that failed the CI gate (#904).

### Security

- Bump `rmcp` to 3.9 to fix RUSTSEC-2026-0462; tool `outputSchema` marks always-serialized nullable fields as `required` (#900).

## [0.9.1] - 2026-11-01

### Added

- `get_tool_support` lists every server of a fanned-out `workspace_symbol_search` with its own status, adds the `unavailable` status and an optional `server` on `initializing`; the outcome list flags servers still indexing through `indexing_in_progress` (#851, #852, #859).

### Changed

- **Breaking:** `RouteSupport` is `#[non_exhaustive]`, drops `Serialize` and `JsonSchema`, gains a unit `Initializing`; fan-out rows are the new `MemberSupport` and `MemberStatus`, and `ServerStatus::Answered` gains `indexing_in_progress` (#851, #852, #859, #861, #868).
- **Breaking:** `LostPublish::File`, `BoundedPublish::into_parts` and `LostFiles::uris` use the new `BoundedUri` (at most 16 KiB); a longer `publishDiagnostics` `uri` is never cached or listed, so the server's entries read `evicted` (#870, #873, #874).
- **Breaking:** `LspNotification`, `PublishDelivery`, `LostPublish`, `TomlDatetime`, `InvalidLspSettings` and `PositionEncoding` are `#[non_exhaustive]`; `PositionEncoding` gains `Display` and `as_str(self)` replaces `to_lsp` (#856, #859, #871, #874).
- **Breaking:** `InboundMessage::UndecodableRequest` and `UndecodableResponse` carry an `UndecodableReason`, `UndecodableNotification` carries a `DroppedNotification`, and `LostPublish`, `LspNotification::LostPublish` and `PublishDelivery::LostUnidentified` are added (#857, #859, #863, #868).
- **Breaking:** `LspServerConfig.initialization_options` is `Option<InitializationOptions>`, and a TOML datetime there is a config load error like in `settings` (`InvalidLspSettings::Datetime` wraps `TomlDatetime`) (#856, #859, #865, #868).
- An unreadable LSP frame within the size limit is classified by the same envelope scanner as an oversized one, so an escaped-key request is no longer answered `-32600` (#860, #862, #868).
- The default clangd launch passes `--rename-file-limit`, so `rename_symbol` is no longer refused above 50 files; the `publish-registry` job is enabled for stable tags (#850, #853, #859).
- Internal: lost publishes share one route and `uri` reading, workspace symbol search shares one request and dedupe path, `get_completions` ranking reuses `EncodingConverter`, and log fields are structured (#854, #855, #856, #859, #872, #874).

### Fixed

- Stdio requests nested past the JSON recursion limit, cut off after `method` and `id`, or skipped by the SDK are answered with `-32700` or `-32600` carrying the request id instead of being dropped (#857, #859).
- An LSP frame between 10 and 256 MiB fails only its own request instead of closing the server connection; larger frames still close it (#857, #859).
- A dropped or undecodable `publishDiagnostics` frame marks its file (or every file of that server when unreadable) `evicted` instead of leaving stale diagnostics as current (#863, #868).
- Lost-file URIs and diagnostics eviction marks with their overflow flag are bounded per server, so one server no longer displaces or flags another (#869, #870, #873, #874).
- `book/src/tools/server-control.md` shows the `coverage` of a fanned-out tool as computed from the aggregate route, and the stdio `-32600` / `-32601` condition is documented (#864, #866, #868).

## [0.9.0] - 2026-11-01

### Added

- `workspace_symbol_search` queries every eligible server of a polyglot workspace, tags each symbol with its server and lists per-server outcomes; a single eligible server keeps the old output (#844, #849).
- `server.json` registry manifest (crates.io package) with a version check in CI and the release workflow; the `publish-registry` job stays disabled (#813, #849).
- Release archives carry build-provenance attestations (#843, #849).

### Changed

- **Breaking:** `get_completions` returns at most 100 items for every server, ranked by match with the typed prefix, and sets `truncated` when it cut (#845, #849).
- **Breaking:** stdio requests over 4 MiB are answered with `-32600` carrying the request id (previously lines over 16 MiB got no response); the limit is fixed (#848, #849).
- **Breaking:** the default clangd launch lifts `--limit-references` and `--limit-results` and logs at error level unless `args` already set them (not applied to wrappers, `clangd-18` or `@file` arguments) (#845, #849).
- **Breaking:** an explicit `handles` claimer no longer hides catch-all servers for `workspace_symbol_search`; servers refused by untrusted mode are never queried or listed (#844, #849).
- **Breaking:** `Capability::name` becomes `as_str` and `Capability` is `#[non_exhaustive]` (#846, #849).
- The `tools/list` size budget is raised to 139,000 B (#844, #849).
- Release workflow: read-only build job, `cross` and its image pinned, `contents: write` only in the upload job, version check before the release is created (#843, #849).
- Dependencies: `rmcp` 3.8, `tokio` 1.54, `hyper` 1.12, `http-body` 1.1, `proptest` 1.12, `rstest` 0.28 and `libc` 0.2.191, with refreshed lockfiles (#828, #829, #832, #833, #834, #835, #836).
- Internal: `spelled_enum!` moved to its own module and applied to the remaining spelling tables, LSP notification methods are typed, `Handshake` replaces the shutdown exit mark, the notification guard is a typestate, sweep enqueue and test fixtures are shared (#810, #846, #847, #849).

### Fixed

- `Debug` of `LspServerConfig` and `LspSettings` no longer prints `initialization_options` or `settings` values (#842, #849).
- Windows workspace file open no longer opens an outside final-entry symlink target before refusing it (#825, #849).

## [0.8.0] - 2026-10-20

### Added

- Subscribers of `lsp-diagnostics://` resources are notified of on-disk edits within about 2 s through a subscription-driven sweep that re-pulls subscribed files when their server's tracked files change, walks the 256 most recent unsubscribed files, and sends `didSave` to servers that advertise `textDocumentSync.save` (#648, #781) (#784, #790).
- Client-cancelled tool calls, calls on a closed connection and timed-out LSP requests send `$/cancelRequest` for their outstanding LSP requests (#687) (#784).
- `McplsServer::with_stop` attaches a stop token so a call stopped by shutdown reports `ServerShutdown` instead of `Cancelled` (#815) (#823).
- Empty `get_references` and `workspace_symbol_search` results carry a typed `index_coverage` note (synced documents, restart seen) (#826).

### Changed

- **Breaking:** errors: `Error::LspServerError` carries a `JsonRpcError` and `ServerErrorResponse` is removed; `Error::TomlDe` wraps `TomlParseError` and omits the source line; `Error::ServerNotFound` renames `source` to `io`; `From<toml::de::Error> for Error` is removed and config read failures are `Error::FileIo` with the path; variant `Display` no longer repeats the cause, use `ErrorChain` (#735, #751, #777, #804) (#778, #790, #811, #823).
- **Breaking:** config and env types: `ServerEnv` uses `EnvValue` and `insert` returns `Result`; `LspServerConfig::args` is `ServerArgs`; `InvalidServerCommand` is an enum; `MAX_ENV_ENTRY_BYTES` and `ServerEnv::check_size` are removed; `EntrySummary.args` becomes `arg_count`; `BuiltinServer::command` becomes `as_str`; `ConfigError::ArgContainsNul` carries `InvalidServerArgs`; `ConfigError::InvalidEnvValue` is added (#751, #793, #799, #816, #819, #820) (#790, #811, #823).
- **Breaking:** `NewName`, `CompletionTrigger` and `SymbolName` use `new` instead of `try_new` and report `InvalidTextField`/`TextField`; their error types are removed and an empty `trigger` is invalid (#745) (#778).
- **Breaking:** document tracking: `DocumentTracker::ensure_open` takes an `OpenRequest` (`Access::{Use, Probe}`, private fields, `OpenRequest::new`); `DocumentTracker::is_open` is removed; `spawn_disk_sweep` returns `DiskSweepHandle` (#783, #798, #802) (#790, #811).
- **Breaking:** `LspServer::spawn` returns `SpawnedServer { server, lanes }`, `ServerStartOutcome::Started` holds it, and the `take_*` receivers are gone (#744) (#778).
- **Breaking:** untrusted launcher: it refuses a shell or interpreter without a script, adding `LaunchTrigger::ProgramFromStdin` and `UnanalyzableLaunch::RelativeOperandAfterChdir`; `InlineFlag` is `Short(char)` or `Long(LongInlineFlag)`, `ShellFlag::PlusC` reports `+c` as written, `cmd` is refused as a runner and `CmdSwitch` and `ShellFlag::SlashC` are removed (#747, #782) (#784, #790).
- **Breaking:** `RestartFailure` gains `Refused` (wire kind `refused`); `RestartFailure`, `TextField`, `RestartOutcome`, `InitPhase`, `BuiltinServer`, the `Invalid*` config errors and the launcher detail enums are `#[non_exhaustive]`; `ServerState::can_accept_requests` is removed (#748, #797, #800, #819, #821) (#778, #811, #823).
- **Breaking:** the `DefinitionResult`, `ReferencesResult` and `DiagnosticSeverity` aliases, `Translator::is_document_open` (now `open_state`), the `lsp::HostOs` re-export and `Serialize` on `JsonRpcResponse` are removed (#748) (#778).
- `JsonRpcError` is re-exported from `lsp`, and `HandshakeClaim` is public (#776, #777) (#790).
- The TypeScript server pin applies to `nodejs`, versioned `node22`-style and `bun` launches, so untrusted mode admits them (#818) (#823).
- Internal: a diagnostics list is serialized once per publish, whole-document and name-addressed tools share one request path each, notification sends and launcher grammar are typed, and restart, respawn, sweep and env code share typed states and single implementations (#743, #746, #801, #803, #805, #818, #819) (#778, #811, #823).
- Dependencies: tokio 1.53.3, schemars 1.2.3, serde_json 1.0.154, tokio-util 0.7.20, toml 1.1.8, proptest 1.12.0, hyper 1.12.0; CI actions bumped (#759-#775).

### Fixed

- Untrusted launcher: refuses a script operand resolving to a device, FIFO or socket (including `/Volumes/Macintosh HD/dev/stdin`), shells and interpreters reading their program from stdin (`bash -s`, `python -`, bare `deno`), distribution names of listed shells and interpreters (`bash-static`, `pwsh-preview`, `py`) with the php `-R`/`-B`/`-E`/`-F` flags, and further code-running spellings (pwsh dash lookalikes, elvish `--c`, fish flag prefixes, cabal and stack run, `cargo r`/`t`, `data:` URLs with tab or newline); the argument backstop runs before every spawn (#734, #736, #740, #782, #787) (#784, #790, #794).
- Config load rejects a NUL byte in server `args` or `env` values and a server `env` table over the host's size limits; read errors name the path (#751, #785, #786, #820) (#790, #794, #823).
- Workspace file opens verify the opened handle against the workspace roots and never open an outside symlink target (FIFO, device): `openat2(RESOLVE_BENEATH)` on Linux, an `O_NOFOLLOW` component walk on other Unix including macOS; on Windows a canonical path over `MAX_PATH` opens inside the workspace (#783, #788, #817) (#790, #794, #823, #826).
- Diagnostics sweep: no `didSave` in untrusted workspaces, sent for reopened files and keyed on a content digest; an unanswered pull no longer stalls other files; shutdown waits for jobs and pulls; resync and `didSave` are bounded by the request timeout; a skipped pass hands its candidates to the running pass; task panics are logged (#789, #791, #798, #806, #809, #820) (#794, #811, #823).
- Lost-publish batches re-check the diagnostics role, announce only changed files and deliver in arrival order; a lost mark under a lexical fallback path marks the symlinked file's entry; recording lost files is no longer quadratic; the mailbox byte budget counts URI bytes (#738, #742, #779) (#778, #790).
- `restart_server`: a refusal before the old process stops reports `refused` and keeps the server running without starting the cooldown; a failed start reports `spawn_failed`; shutdown answers with a tool error; a cancelled call leaves no half-done restart, unannounced respawn, unsent `didClose` or lost notification (#687, #736, #797, #807, #815) (#784, #811, #823).
- Protocol: a repeated `initialize` answers `-32600`; undecodable params of a known method answer `-32602`; a response with both `result` and `error` keeps the error code so `-32801` retries; `get_completions` rejects an empty `trigger` while parsing (#745, #750, #737, #776) (#778, #790).
- Client-supplied paths, resource URIs, cursors and method names are escaped and bounded in error messages, including `DocumentNotFound` and `PathToUri` through `EchoedPath`; the dropped-frame log escapes the method; a duplicate server id error prints no arguments, and secrets in server arguments and environment values stay out of `Debug` output (#749, #780, #816) (#778, #790, #823, #826).
- `tools/list` descriptions are whole sentences, a cancelled tool call logs no warning and the late reply to a timed-out request logs none, the child-exit warning reports the grace applied, and Windows environment variable names fold case over the Basic Multilingual Plane only (#738, #807, #814, #820) (#778, #811, #823).

## [0.7.0] - 2026-10-07

### Added

- New tools: `get_selection_ranges` and `get_folding_ranges` (#644); `go_to_declaration`, `restart_server` and symbol-name addressing (`symbol_name`, `symbol_kind`, `container`, `resolved_symbol`) on seven tools (#591); `prepare_type_hierarchy`, `get_supertypes`, `get_subtypes`, `prepare_rename`, `get_document_highlights` and `format_range` (#609); `get_tool_support` (#540).
- Opt-in `context: "enclosing_symbol"` on location tools and `get_diagnostics` (#609, #640).
- Untrusted-workspace mode: `--workspace-trust untrusted` with repeatable `--allow-server <id>` starts only named servers, refuses configs and executables inside the workspace, and spawns with a workspace-free `PATH` and login home (#647); closed-set analysis of shells, inline interpreters, package and task runners, exec wrappers and launcher arguments (#682, #708, #719, #721, #723, #724, #725, #727, #739).
- HTTP: per-session `resources/updated` on GET streams (#525), `subscriptions/listen` with retryable error `-32053` (#536), stream liveness probing and listen leases (#543, #551, #553, #596), `--http-allowed-origin` and `--http-allowed-host` with typed `AllowedOrigin`/`AllowedHost` (#597, #610, #614), header, body, write-stall and connection-cap limits (#546, #614).
- Config: per-server `settings` served on `workspace/configuration` (#598, #614); `selection = "auto"` starts native `tsc --lsp --stdio` when TypeScript 7 is installed (#639); typed config values (`FilePattern`, `FileExtension`, `ProjectMarker`, `SearchDepth`, `ServerCommand`, `ToolSet`, `BoundedText`, `LogFormat`, `ConfigError`) (#682).
- Tool results report `positions_degraded` (#520), `push_notifications_degraded` (#520), diagnostics `availability` and `origin` (#682), and `indexing_in_progress` on signature help, inlay hints and hierarchy preparation (#682); `restart_server` reports `loading` (#682).
- LSP servers and their descendants die with mcpls on any exit (Windows Job Object, Unix watchdog group) (#541, #546, #596).
- Install and PATH guidance for a missing LSP server, with hints for the six builtin servers (#530); workspace roots admit root-level system symlink spellings such as `/tmp` on macOS (#609).
- `mcpls-bench` (unpublished) latency harness with scenarios, comparison targets, process-tree RSS and a scheduled workflow (#540, #548, #596, #639).
- `proptest` properties and a `cargo-fuzz` target for the LSP frame parser (#546); `SECURITY.md` trust model (#609).
- Docs: user guide is an mdBook in `book/` published to GitHub Pages (#702); issue forms, code of conduct and accessibility policy (#741).

### Changed

- **Breaking:** MSRV raised from 1.88 to 1.99 (#577); rmcp bumped to 3.5.1 (#536, #682).
- **Breaking:** every tool returns `structuredContent` with an `outputSchema`, result keys are snake_case, `positions_degraded` is `"request"`/`"response"`, retryable error `data` keys are `server_id` and `elapsed_secs` (#520, #546).
- **Breaking:** an undeclared tool argument is rejected with the accepted fields named, every `tools/list` input schema sets `additionalProperties: false`, and inputs (`new_name`, `trigger`, `restart_server` targets, kind filters, `tab_size`, `min_level`) are parsed into bounded types at the MCP boundary (#640, #610, #708, #730, #739).
- **Breaking:** positions are validated at the boundary (line or column 0 or above 1,000,000 is `-32602`, a line past the document end is rejected) and a lone `\r` ends a line (#513, #637, #640, #682).
- **Breaking:** `get_diagnostics` merges through the cache, answers from the push cache for servers without a pull provider, and reports `origin: "cache_after_failed_pull"` after a failed pull (#671, #682, #708); cache and tool-support snapshots are shared (#708).
- **Breaking:** `get_tool_support` `routes[].language` becomes `routes[].languages` (#549); `prepare_rename` maps `-32001` to `not_renameable` (#640); `workspace.max_file_size` is capped at 1 GiB (#489, #537).
- **Breaking:** workspace roots are typed (`WorkspaceRoots`, `ConfiguredRoot`, `WorkspacePath`, `ClientPath`), kept as written at load and canonicalized at startup; rename and code-action edits accept alias spellings but need a canonical path under a root (#533, #552, #580, #637, #685).
- **Breaking:** config values are typed and rejected at load (`TimeoutSecs`, `PositionEncodings`, `LanguageId`, `EnvKey`, `ServerEnv`, `LaunchCommand`, `CommandStem`, `HostOs`, `file_patterns` forms, `project_markers`, `handles`); `--config` must be a regular file; unknown `--log-level` is rejected; `AllowedHost` rejects ports 0, 80 and 443 (#635, #637, #639, #682, #685, #708, #721, #731, #739).
- **Breaking:** the default TypeScript server pins `tsserver` to the bundled one for symlink, npm shim, pnpm global and `node`/`bun <abs cli.mjs>` launches; other launchers log a warning (#609, #647).
- **Breaking:** errors are typed and chained (`ServerFailedToStart`/`StartupFailure`, `ServerNotFound`, `ServerExitedDuringInit`, `ShutdownTimeout`, `PositionBeyondDocument`, `InvalidClientPath`, `ErrorChain`, `SizeExceeded`, `Config(ConfigError)`) with redacted text, bounded stderr excerpts and install hints; several old variants are removed (#527, #529, #530, #534, #537, #552, #610, #637, #682, #708, #720, #739).
- **Breaking:** notification, JSON-RPC and diagnostics types are typed (`Lane`, `ServerMessage`, `JsonRpcVersion`, `DocumentVersion`, `DiagnosticsOrigin`, `ReportedSeverity`, `NotificationInbox`); a response with both `result` and `error` or a `jsonrpc` other than `"2.0"` is undecodable; internals of `NotificationCache`, `DocumentTracker` and `LspServer` are no longer public (#512, #671, #708, #719, #729, #739).
- **Breaking:** the Translator, bridge and HTTP APIs change shape (`register_server_complete`, `ResultContext`, `CheckedHierarchyItem`/`HierarchyItem`, `ToolKind` variants, `TabSize`, `HttpConfig::new` takes only the address, `HttpPath`, `SessionLimit`, `RequestBodyLimit`, `ProjectConfigStatus`, `SubscriptionRegistry` moved to `mcp`, `ServerInitConfig` private fields) (#512, #525, #530, #590, #591, #609, #610, #614, #637, #639, #640).
- **Breaking:** HTTP serves HTTP/1 only, answers `403` to a non-loopback `Origin`, ends listen streams after 15 to 30 minutes unless liveness is `off`, and keeps application errors at HTTP 200 (#546, #551, #590, #596, #682).
- **Breaking:** on Unix each server leads its own process group behind a watchdog and is killed with its descendants on exit, shutdown, respawn and restart; `processId` is `null` in `initialize` (#541, #546, #591, #596).
- **Breaking:** release binaries use `panic = "unwind"` so a panic no longer orphans LSP children (#530); the workspace forbids `unsafe_code` (#546).
- Language servers start concurrently, bounded by `workspace.max_concurrent_server_starts` (default 8) (#590, #610).
- Tool results redact configured secrets in server text as `[redacted:NAME]`; JSON logs and server control characters are escaped (#546, #599, #610, #614).
- Result caps use one shared item budget and edits are tallied (`DroppedEdits`) (#487, #498, #519); positions and size arithmetic are typed and checked (#512, #546).
- `lib.rs` and `transport.rs` split into `runtime/` and `transport/` submodules, log targets move accordingly (#638).
- `tools/list` payload shrinks from about 181 KB to about 122 KB (#637).
- CI pins actions to commit SHAs, runs weekly advisory and fuzz scans, builds `fuzz/`, checks `cargo check -p mcpls --locked`, and `cargo-deny` rejects unknown sources and yanked crates (#546, #549, #590).

### Removed

- **Breaking:** `Error::InvalidConfig`, `Error::InvalidUri`, `language_for_extension`, `validate_kind_filter`, `resolve_kind_filter`, `ConfigError::EmptyWorkspaceRoot`, `TsserverKept::UnsupportedPlatform`, `LspServer::spawn_batch`, `LspServerConfig::should_spawn` and `ServerHeuristics::is_applicable` (#682, #685, #610, #708).

### Fixed

- Bump the pinned `dtolnay/rust-toolchain` action so release builds install the current stable Rust instead of the runner's preinstalled 1.98.1 (#758)
- Diagnostics: stale pushed errors no longer outlive a fresh pull, `publishDiagnostics` bursts are coalesced per file instead of dropped, lost publishes are marked `evicted`, symlink-spelled publishes are keyed canonically and notify subscribers, pulls are stored and notify `lsp-diagnostics://` subscribers, and startup failures are reported instead of an empty list (#532, #535, #552, #671, #708, #726, #739).
- A language-server response or message that cannot be decoded fails only its own request; a panic in an init task, pump or handler is contained and reported (#528, #537, #644, #682).
- Servers that wait for a configuration push, such as pyright, answer requests; an empty `settings` key is rejected and `workspace/configuration` answers non-object items with `null` (#610, #637).
- Configured secrets are redacted from diagnostics, progress text, server messages, errors, wire traces and spawn arguments (#590, #610).
- HTTP: abandoned sessions expire, stalled peers and slow readers are cut, an invalid `--http-path` no longer panics, session ids are not logged, and a client answering probes is no longer dropped (#536, #590, #600, #610, #637).
- Unix descendants that call `setsid` or `setpgid` are killed on exit and respawn (#541, #542, #596).
- Roots keep their configured symlinked spelling; paths outside every root are rejected before filesystem access; bad `file_path` values return `-32602` (#533, #552, #580).
- Columns past a line end clamp instead of raising a false `positions_degraded`; tuple signature labels return label text; `didClose` is no longer sent for a reopened evicted document; in-flight documents are not evicted; tracker line lookups no longer scan (#488, #503, #511, #515, #520, #537).
- TypeScript guidance pins `typescript@6` and names a TypeScript-7-only install in init errors (#635); native `tsc` selection works on Windows (#685).
- Flaky tests (`test_run_http_enforces_loopback_origin`, `test_timeout_handling`, `test_diagnostics_with_error`) and dead-code lints without `transport-http` (#466, #473, #491, #517, #518, #519, #524, #537, #601).

## [0.6.0] - 2026-09-21

### Added

- Workspace-indexing readiness is now also tracked from a generic LSP `$/progress` `begin`/`end` sequence, not just rust-analyzer's `experimental/serverStatus` — mcpls now advertises `window.workDoneProgress` at `initialize` and answers `window/workDoneProgress/create`, so any spec-compliant server (gopls, pyright, tsserver) can report indexing progress and be gated on. (#433)
- New `[[lsp_servers]] indexing = "disabled"` config option to opt a server out of workspace-indexing readiness gating entirely. (#433)
- New `workspace.indexing_ready_timeout_seconds` config option (default 30) to make the workspace-indexing readiness wait bound configurable. (#450)
- `mcpls-core` now publishes `[package.metadata.docs.rs]` metadata so docs.rs builds with every feature enabled, including the `transport-http` feature; `Transport::Http`, `HttpConfig`, and other `transport-http`-gated items are now annotated and visible on the published docs. (#439, #448)
- Read-only navigation results (`get_definition`, `get_references`, `get_implementation`, `get_type_definition`, call hierarchy, `search_workspace_symbols`) now carry an advisory `out_of_workspace` flag on each returned location, set when it falls outside every configured workspace root, so an MCP client can apply its own policy without mcpls filtering the result. (#428, #448)

### Changed

- Bump rmcp from 3.2.0 to 3.4.0; switch from the now-deprecated `rmcp::model::ServerInfo` alias to `ServerConfig` (imported as `RmcpServerConfig` to avoid clashing with `mcpls_core::config::ServerConfig`). (#407)
- **`LspNotification::Progress`** — Breaking change: now wraps `lsp_types::ProgressParams` instead of a bare `{ token, value }` pair. (#433)
- rust-analyzer's pre-`experimental/serverStatus` startup now also gates whole-workspace queries, since it emits `$/progress` during that window too; previously that window was ungated. (#433)
- Accepted cost: for a server that emits per-request `$/progress` (e.g. gopls, pyright), every whole-workspace query landing within 3s after any of that server's `$/progress` `end` frames now waits out that settle window, not just queries during the initial workspace load — a deliberate trade-off to keep the multi-phase-load re-gating correct; bounded, and avoidable per server via `indexing = "disabled"`. (#433)
- `LspClient` gained `notify_typed`, deriving the LSP method string from the notification's `lsp_types::Notification` type instead of a hand-picked string; the initialize/initialized/shutdown/exit handshake and document open/change notifications now go through the typed request/notification API. (#436)
- Replaced the `&'static str` + closure pair used to gate MCP tool calls on LSP server capabilities with a single `Capability` enum, so the reported capability name and the check that verifies it can no longer drift apart. (#436)
- Deduplicated `LspNotification::parse`'s four deserialize-or-fallback match arms into a shared helper, sourcing method-name constants from `lsp_types` instead of string literals (no behavior change). (#449)
- `Error::WorkspaceIndexing` now maps to a distinct JSON-RPC server-error code instead of the generic internal-error code. (#450)
- Extracted a shared bounded-read helper used by both config loading and document disk reads, keeping their size-check/UTF-8-validation ordering from drifting apart. (#443, #446)
- Bump dirs from 6.0.0 to 7.0.0 (#405)
- Bump toml from 1.1.5+spec-1.1.0 to 1.1.6+spec-1.1.0 (#408)
- Bump rstest from 0.26.1 to 0.27.0 (#409)
- CI: bump cargo-bins/cargo-binstall from 1.22.0 to 1.23.0 (#406)

### Fixed

- Navigation, hover, diagnostics, and other position-bearing MCP results now carry a `positions_degraded` flag, set whenever a returned position's column could not be converted for encoding (disk-read budget exhausted, unresolvable server path, oversized file, invalid UTF-8, or a line past EOF), so a caller can tell when returned columns may be unreliable instead of silently receiving a mismatched value. (#497, #502)
- `DocumentTracker` now evicts the least-recently-used, unlocked document (sending `textDocument/didClose` to the LSP server) instead of permanently refusing every new document once `workspace.max_documents` is reached, so a long-running session no longer wedges after opening the configured file limit. (#495, #502)
- `shutdown` and `exit` are now sent without a `params` key instead of `"params": null`. tsgo rejects the null form with `-32602 expected empty, got: null` and never exits, so every mcpls shutdown against tsgo fell through to the 3s kill-on-timeout path. (#404)
- Call hierarchy (`get_incoming_calls`/`get_outgoing_calls`) now percent-decodes `file://` URIs before resolving them on disk, fixing lookups for files whose path contains a space, non-ASCII character, or other reserved character. (#421)
- `get_hover`, `get_definition`, `get_implementation`, `get_type_definition`, `get_references`, `rename_symbol`, `get_completions`, and `get_code_actions` now wait for the routed LSP server to finish its initial workspace indexing (when a readiness signal shows it is still in progress) instead of silently answering from a partial index; a bounded timeout surfaces an explicit "still indexing" error rather than an unqualified empty result. mcpls now also declares the `experimental.serverStatusNotification` client capability, which rust-analyzer requires before it will ever emit this readiness signal. (#421)
- Fixed a `u32` overflow in `lsp_to_mcp_position` when a routed LSP server reports `line`/`character` at or near `u32::MAX` (a valid LSP 3.17 "end of line" sentinel); it now saturates instead of panicking or silently wrapping to 0. (#426)
- `rename_symbol` and `get_code_actions` now drop `WorkspaceEdit` entries whose URI falls outside the configured workspace roots, matching the containment check diagnostics already applied — a compromised or misbehaving LSP server can no longer smuggle an out-of-workspace file write into an edit the MCP client would apply as authoritative. `get_document_symbols`' legacy flat (`SymbolInformation`) response shape no longer trusts the server-reported per-entry URI for position-encoding conversion either, always normalizing against the queried document itself. Read-only navigation results (`get_definition`, `get_references`, `get_implementation`, `get_type_definition`, call hierarchy, `search_workspace_symbols`) are deliberately left unfiltered, since a legitimate result routinely points outside the workspace (e.g. the standard library or a dependency). (#426)
- Fixed `get_code_actions` silently dropping edits from language servers that respond with `WorkspaceEdit.documentChanges` instead of the legacy `changes` map. (#429, #431)
- `rename_symbol` and `get_code_actions` results now carry a `dropped` field with a per-reason count whenever `convert_workspace_edit` withholds a `WorkspaceEdit` entry (out-of-workspace URI, unsupported file-operation change, or unsupported snippet edit), so an MCP client can tell "nothing to rename" apart from "some of the rename was withheld" instead of relying on log output alone. (#475, #483)
- `get_code_actions` now resolves code actions a language server deferred (`edit: None`, `data: Some(...)`) via `codeAction/resolve` instead of returning them with no edit. (#432, #435)
- Fixed a broken rustdoc intra-doc link to the feature-gated `Transport::Http` that broke `cargo doc` on a default-feature build. (#437)
- CI's `docs` job now also builds rustdoc with default features, catching feature-gated doc-link breakage like the one fixed in #437 that `--all-features`-only builds masked. (#438, #440)
- CI's `test-e2e` job filter now runs every `#[ignore]`d integration test instead of only those with "e2e" in their name, closing a gap where 22 ignored tests silently never ran in CI. (#430, #440)
- `get_diagnostics`, `get_cached_diagnostics`, and the `mcpls-diagnostics://` resource now flag `indexingInProgress: true` when the routed server is still indexing. (#450)
- Position-encoding conversion now enforces `workspace.max_file_size` on documents it reads from disk rather than reading them unbounded. (#427, #441)
- Disk reads now reject non-regular files (e.g. FIFOs, character/block devices) instead of trusting their reported size, closing a hang and size-limit bypass. (#418, #441)
- A respawned LSP server now re-acquires workspace-indexing readiness on its own: the replacement process's lifecycle-lane notifications (`$/progress`, `experimental/serverStatus`) are wired into the shared notification cache instead of being drained and discarded, so it no longer stays stuck `Unknown`/fail-open until the whole mcpls process restarts. (#425)
- `get_incoming_calls`/`get_outgoing_calls` now wait for the routed LSP server to finish its initial workspace indexing, closing a gap where these whole-workspace queries bypassed the indexing-readiness gate applied to `get_references` and the other whole-workspace tools. (#423)
- Fixed a response-registration race in `LspClient` where a reply arriving before the caller finished enqueuing its request could be silently dropped, causing the caller to wait out the full request timeout instead of receiving it; also closed the same window in respawn test fixtures, which previously replied to LSP requests without reading them first. (#447, #452)
- Disk reads on Windows now reject non-disk file types (e.g. reserved device names like `CON`, `COM1`, `NUL`) via `GetFileType`, bounding the content read; the open itself can still block on Windows, which has no `O_NONBLOCK` equivalent. (#442, #446)
- The e2e job now installs the `rust-src` component and `test_hover_on_std_vec` waits for std-lib indexing readiness, fixing a hover flake on a std-lib symbol. (#453, #455)
- **`LspTransport::new`** — Breaking change: now returns `(LspTransport, LspTransportReader)` instead of one value; `LspClient`'s inbound read is cancel-safe, fixing LSP stream desync. (#451, #456)
- In-flight LSP requests now fail immediately with `Error::ServerTerminated` when the message loop exits (transport error, reader task gone, or shutdown), instead of each caller blocking for the full request timeout. (#458, #463)
- **`kind` fields on `get_document_symbols`, `workspace_symbol_search`, `get_completions`, and `get_inlay_hints`** — Breaking change: now the raw LSP numeric kind (`u32`) instead of a lossy `Debug`-string rendering or a narrowing `Option<u8>`; `workspace_symbol_search`'s `kind_filter` now also accepts that numeric value. (#467, #472)
- Resource subscriptions are now scoped per HTTP session instead of shared process-wide, fixing cross-session unsubscribe and subscription-cap leakage. (#478, #484)
- `resources/subscribe`/`unsubscribe` now reject requests served over rmcp's stateless per-request HTTP path with an explicit error instead of silently dropping the subscription. (#482, #490)
- **`ResourceSubscriptions::subscribe`** — Breaking change: now returns `Result<bool, SubscriptionError>` instead of `Result<bool, String>`. (#478, #484)
- Project-marker recursive search now correctly respects `.gitignore` again: `standard_filters(false)` was applied after `git_ignore(true)`, silently negating it and letting the walk descend into gitignored directories. (#476, #485)
- Caller-fault errors (`InvalidToolParams`, `PathOutsideWorkspace`, `NotARegularFile`, `InvalidUri`, `DocumentNotFound`, `FileSizeLimitExceeded`, and a `FileIo` caused by a nonexistent path) now map onto JSON-RPC `-32602` (`INVALID_PARAMS`) instead of the generic `-32603` (`INTERNAL_ERROR`); `ServerInitializing` and `WorkspaceServersInitializing` now get their own retryable JSON-RPC code with a structured `data` payload, matching `WorkspaceIndexing`. `read_resource`/`subscribe`'s workspace-roots-empty rejection (`NoWorkspaceRoots`, a server misconfiguration, not caller-fault) now correctly maps to `-32603` instead of the `-32602` those two handlers previously returned for it by mistake; `DocumentLimitExceeded` (aggregate tracker state, not a per-request bad parameter) stays on `-32603` too. (#479, #485)
- `LspServerError` now maps onto JSON-RPC `-32602` (`INVALID_PARAMS`) when its message is the recognized "position out of range for this document" shape, instead of always `-32603` (`INTERNAL_ERROR`); a resource-subscription limit reached (`SubscriptionError::LimitReached`) now goes through the same caller-fault/server-fault classifier as every other error instead of being hand-mapped to `INVALID_PARAMS`, and stays on `-32603` like `DocumentLimitExceeded`. (#496, #501)
- `unsubscribe` now resolves a stale request URI (e.g. the file was deleted since subscribing) against the alias `subscribe` recorded for it, instead of falling back to the raw URI as a subscription-set key that was never actually recorded under — closing a leaked, un-removable subscription slot. (#499, #501)

### Security

- LSP frame header parsing is now bounded on both single-line length and header count per frame, closing an unbounded-memory-growth path from a malicious or malfunctioning spawned LSP server. (#457, #463)
- CodeQL workflow now triggers on `pull_request` instead of `pull_request_target`, closing a "pwn request" path where a fork PR's `build.rs`/proc-macros ran during `autobuild` with a base-repository `GITHUB_TOKEN` and could poison the default-branch Actions cache. (#464, #469)
- **Workspace-roots validation now fails closed** — Breaking change: the diagnostics pump and rename/code-action edit filtering previously allowed unrestricted access when no workspace roots were configured; both now reject with no unrestricted opt-in, so embedders must call `Translator::set_workspace_roots` with real roots before serving any path-taking request. (#449)
- Position-encoding conversion no longer amplifies one LSP response into unbounded disk reads: line text is now cached and read incrementally per response, and a per-response byte budget bounds the disk I/O any navigation/references/workspace-symbol/call-hierarchy/inlay-hints/rename response can trigger; references, goto-X, and workspace-symbol are additionally capped on result count. (#474, #486)

## [0.5.0] - 2026-09-06

### Added

- `specs/constitution.md` documenting project-wide principles for the SDD spec package; resolves the `[[constitution]]` wikilink dangling across all specs. (#394)
- Added end-to-end and TOML parse-error test coverage for `workspace.max_documents`/`max_file_size` resource-limit config. (#376)
- `[mcp].tool_prefix` config option: prefixes every MCP tool name with `{tool_prefix}_`, letting a client tell apart tools from multiple concurrently running mcpls bridges. (#377)
- Structured tool output (`outputSchema` + `structuredContent`) for `get_diagnostics`, `get_definition`, `get_references`, and `get_document_symbols`. (#397)

### Changed

- README now documents that the HTTP transport (`--listen`) has no built-in authentication and requires a reverse proxy for non-loopback binding. (#400)
- Modernized `specs/bridge/003-rwlock-translator` and `specs/mcp/002-mcp-resources-diagnostics` to the current spec template (YAML frontmatter, numbered sections, FR/NFR tables). (#394)
- **`McpConfig`** — Breaking change: gained a `tool_prefix` field; exhaustive struct-literal construction of `McpConfig` no longer compiles. (#377)
- Relocated the SDD spec package from `.local/specs/` to repo-root `specs/`, reorganized into functional blocks (config/lsp/mcp/bridge/runtime/testing) with block-scoped numbering, and added retroactive specs for previously undocumented core subsystems (position encoding, config discovery, LSP lifecycle, document tracker sync, MCP tool routing). (#368)
- **`DocumentTracker::update`** — Breaking change: now `async`, serializing against `ensure_open` for the same path. (#363)
- Bump rmcp from 3.1.4 to 3.2.0 (an `initialize` request naming `protocolVersion: 2026-07-28` now receives the server's negotiated legacy version in response instead of an echo of the requested version — rmcp behavior change) and reorder `mcpls-core` `Cargo.toml` dependencies into alphabetical order. (#364)
- **`ToolKind`/`NoServerReason`** — Breaking change: both marked `#[non_exhaustive]`; `ToolKind::ALL` is now `&[ToolKind]` instead of a fixed-size array. **`WorkspaceConfig::get_language_for_extension`** — Breaking change: renamed to `language_for_extension`. (#366)
- **`Translator::handle_*` position-based methods** — Breaking change: now take a `Position { line, character }` struct instead of two adjacent bare `u32` arguments, so a call site can no longer swap `line`/`character` without a compile error. (#367)
- Replace unmaintained `lsp-types` (gluon-lang) dependency with `gen-lsp-types` 0.11.0 (pinned); `lsp_types::` import paths are unchanged. **`Uri` parsing** — Breaking change: `Uri` no longer validates its input, so a malformed MCP-supplied URI in `get_incoming_calls`/`get_outgoing_calls` now surfaces as a file-not-found error instead of an invalid-parameter error. **`search_workspace_symbols`**/**`rename_symbol`** — Breaking change: symbols without a location range are now dropped instead of given a fabricated placeholder range, and LSP-3.18 snippet-shaped rename edits are now dropped instead of their literal placeholder syntax (e.g. `${1:name}`) being written into the file. (#375)
- `workspace/symbol` `kind_filter` validation now derives its accepted names from `SUPPORTED_SYMBOL_KINDS`, the same single source of truth used by the `initialize` handshake, instead of a separately hand-maintained string list. Replaced the hand-rolled `DiagnosticRequestParams` workaround with upstream `lsp_types::DocumentDiagnosticParams` directly; wire format is unchanged. (#383)
- Consolidated the duplicated `handle_definition`/`handle_implementation`/`handle_type_definition` go-to-X handlers and their response-flattening helpers in `bridge::translator::navigation` behind a shared generic path; behavior is unchanged. (#386)
- **`NotificationCache::get_diagnostics`/`Translator::get_client_for_file` renamed to `diagnostics`/`client_for_file`** — Breaking change: drops the redundant `get_` prefix per Rust API guidelines C-GETTER, revisiting a previous entry in this changelog (#293) that had left `get_diagnostics` unchanged as a keyed lookup rather than a plain accessor. (#387)
- **`LspTransport::new`** — now accepts any `AsyncWrite`/`AsyncRead` pair instead of only `ChildStdin`/`ChildStdout` (source-compatible for every existing caller), so tests can wire it to an in-memory `tokio::io::duplex` pipe instead of a real subprocess; `LspTransport`'s `Debug` output changed from a derived field dump to a fixed `LspTransport { .. }`. (#396)
- **`Error::LspServerError`** — Breaking change: `Display` no longer forwards the upstream LSP server's raw error message verbatim when it matches rust-analyzer's internal "Invalid offset" out-of-range error, replacing it with a clean `"position out of range for this document"` message; a caller string-matching on the raw text of that specific error will no longer see it (the raw text is still available via the `message` field). (#399)

### Removed

- Removed the dead `mock_lsp` test module and de-duplicated rust-analyzer-availability test guards into `skip_if_no_rust_analyzer!`. (#376)
- **`mcpls_core::mcp::{PositionParams, RangeParams, ReferencesParams, RenameParams, CompletionsParams, DocumentSymbolsParams, FormatDocumentParams, WorkspaceSymbolParams, CallHierarchyCallsParams, DiagnosticsParams}`** — Breaking change: `mcp::mod`'s `pub use tools::{...}` re-export block is removed entirely. This includes `PositionParams`, which a previous entry in this changelog (#302) told embedders to use directly after the position-only wrapper structs were collapsed into it — that guidance no longer applies. No in-tree caller ever named any of these types through `mcp::mod` (every tool handler in `server.rs` extracts them via `Parameters<T>` from `mcp::tools` directly), and MCP tool arguments are ordinary JSON matching each tool's published schema, not a Rust type a caller needs to name. No deprecation shim, per pre-1.0 policy. (#367)
- **`mcpls_core::Error`** — Breaking change: removed four never-constructed variants (`Shutdown`, `Config`, `EncodingError`, `PartialServerInit`); their intent is already covered by `ServerTerminated`/`InvalidConfig`/`ConfigNotFound`/`AllServersFailedToInit`. No deprecation shim, per pre-1.0 policy. (#373)

### Fixed

- E2E test harness (`McpClient::spawn_with_args`) now honors `CARGO_TARGET_DIR`/`CARGO_BUILD_TARGET_DIR` when locating the built `mcpls` binary, instead of hardcoding `target/debug/mcpls`; spawn failures now report the resolved path. (#400)
- Retried transient LSP errors (`-32802` `ServerCancelled`, allowlisted `-32801` `ContentModified`) no longer log at `error!` before the retry succeeds, avoiding false-positive alerts in log-based monitoring; `error!` is now reserved for errors actually surfaced to the caller. (#401)
- LSP `-32801` (`ContentModified`) error responses are now retried automatically for read-only/idempotent tool calls (hover, references, diagnostics, etc.), using the same attempt budget and backoff already applied to `-32802` (`ServerCancelled`); mutating requests (rename, formatting, code actions) are excluded. Also corrected a doc comment that mislabeled `-32802` as "content modified". (#390)
- `NotificationCache` now derives the diagnostics cache fair-share budget automatically from the number of publishing servers when `set_diagnostics_route_count` is never called, instead of silently defaulting to an unpartitioned budget. Cache eviction now prefers evicting empty ("file is clean") diagnostics entries over real ones, including across servers sharing the same eviction victim, so a stream of clean-file notifications can no longer displace actual diagnostics from the cache. (#379)
- Diagnostics push notifications no longer silently vanish after an LSP server respawn; `get_cached_diagnostics`/resource reads now flag when they're degraded. (#363)
- `document_symbols` no longer redundantly recomputes the same range twice for flat (`SymbolInformation`) responses. HTTP transport now catches a repeat shutdown signal received during the connection-drain window and cuts the drain short instead of waiting out the full timeout. Corrected a broken assertion in the ignored `test_diagnostics_with_error` integration test (test-only; no production behavior change). (#365)
- Capped nextest concurrency for `fake_lsp_client()` subprocess-mock tests (`bridge::translator`, `bridge::state`, `lsp::client`, `lsp::lifecycle`) to reduce, though not eliminate, a rare 120s hard timeout / spurious test failure caused by OS process contention under full parallel load (test-only; no production behavior change). (#380)
- Replaced the `cat`/`echo` subprocess loopback mock LSP transport, duplicated near-verbatim across `bridge::translator`, `bridge::state`, `lsp::client`, and `lsp::lifecycle`, with a single shared `tokio::io::duplex`-based harness (`crate::test_lsp`); `LspServer`'s test-only fixtures (`new_for_test`, `new_for_test_with_encoding`, `fake_lsp_server`) no longer spawn a placeholder child process either (`LspServer`'s internal `child` field is now `Option<tokio::process::Child>`), so no subprocess spawn remains anywhere in this mock path. The shared harness's `read_framed_message` also gained an EOF guard and a 30s read timeout, so a stuck or mismatched test fails fast with a clear panic instead of spinning until an external 120s test-runner kill. An initial version of this change (subprocess loopback removed, but the placeholder child spawn and the EOF/timeout guard still missing) reproduced the same 120s hang / spurious-assertion family the nextest cap was mitigating (3/25 uncapped, 1/25 capped full-suite stress runs) with a live-hang sample showing a lost wakeup/deadlock rather than spawn contention; after the placeholder-spawn removal and the read guard above, stress testing at up to 4x that sample size reproduced zero failures across 630 runs. Removed the `subprocess-mock-pipe` nextest test-group added in #380 accordingly — it was never addressing this flake's actual cause. (test-only; no production behavior change) (#396)

## [0.4.0] - 2026-09-05

### Added

- **Hierarchical document-symbol support** — advertise `textDocument.documentSymbol`, including every LSP symbol kind, during initialization so servers such as Pyrefly return document symbols. (#78)
- **Optional `[mcp]` config section** — `title`, `description`, and `instructions` override `serverInfo.title`/`serverInfo.description`/`ServerInfo.instructions` in the MCP `initialize` response. All three default to the existing hardcoded text when omitted; `instructions` replaces the built-in capability blurb rather than appending to it. Each field is capped (128/1024/4096 UTF-8 bytes respectively), enforced by `ServerConfig::validate()`. (#347)

### Changed

- **`McplsServer::new`/`BridgeContext::new` signatures** — Breaking change: both now take an additional `mcp: McpConfig` parameter, carrying the new `[mcp]` section (see Added) through to `get_info`. `ServerConfig`/`BridgeContext` (both `pub`, neither `#[non_exhaustive]`) also gain a public `mcp` field, breaking any downstream struct-literal construction. Acceptable pre-1.0. (#347)
- Bump rmcp from 3.1.0 to 3.1.4 (#336, #341)
- Bump clap from 4.6.5 to 4.6.6 (#335)
- Bump thiserror from 2.0.19 to 2.0.20 (#334)
- CI: bump mozilla-actions/sccache-action from 0.0.10 to 0.0.11 (#332)
- CI: bump Swatinem/rust-cache pinned commit (#333, #340)
- CI: bump lewagon/wait-on-check-action from 1.9.0 to 1.9.1 (#338)
- CI: bump dorny/paths-filter from 4.0.2 to 4.0.3 (#339)
- CI: bump cargo-bins/cargo-binstall from 1.21.1 to 1.22.0 (#342)
- CI: bump softprops/action-gh-release from 3.0.2 to 3.0.3 (#346)

### Removed

- **`async-trait` direct dependency** — dropped from the workspace and `mcpls-core`; unused now that no trait in the crate needs it, remains available transitively through `rmcp`'s own optional dependency when its `--all-features` build enables it. (#343)

### Fixed

- **Repeat `SIGTERM`/`SIGINT` during shutdown cleanup can now force-quit a stuck cleanup** — previously, a signal arriving while `shutdown()` was mid `shutdown_servers`/LSP-init cleanup had no listener to catch it and was silently discarded, making that window uninterruptible short of `SIGKILL`. `shutdown()` now re-registers its own signal handler for the duration of cleanup, so a repeat signal there triggers an immediate exit. (#350)
- **Explicit relative `workspace.roots` no longer fail LSP initialization with `Invalid workspace root`** — configured roots are now made absolute and canonical before `ServerInitConfig` is built, while the URI layer continues to reject any relative path that reaches it. Roots loaded from a TOML file resolve against that file's directory, making committed `--config`/`MCPLS_CONFIG` files independent of launcher cwd; relative roots on caller-built `ServerConfig`s resolve against process cwd. A missing relative root now fails early with a clear invalid-configuration error instead of becoming an invalid `file://` URI. Absolute roots and the empty-roots cwd fallback retain their existing behavior. (#345)
- **Four residual `workspace.roots` resolution edge cases from #345** — an all-absolute `workspace.roots` no longer requires a successful `current_dir()`/`config_dir` canonicalization to start `mcpls` or load a config file; the auto-discovered global/user config (`~/.config/mcpls/mcpls.toml`) now resolves a relative root against the process cwd instead of its own directory, matching pre-#345 behavior; a Windows root with no drive/UNC prefix (e.g. `\workspace`) or a drive-relative root (e.g. `C:workspace`) now joins correctly under the base directory instead of silently discarding it; and an empty `workspace.roots` entry (`roots = [""]`), which previously loaded silently and resolved to the base directory, is now rejected by `validate()` with a clear invalid-configuration error. (#351)

## [0.3.9] - 2026-08-05

### Added

- **`workspace.max_documents`/`workspace.max_file_size` TOML config fields** — expose `DocumentTracker`'s previously hardcoded resource limits (100 open documents, 10MB max file size) for configuration, following the existing `heuristics_max_depth` flat-field-on-`[workspace]` pattern. `0` disables either limit, matching `ResourceLimits`'s existing semantics; omitting either field preserves today's defaults unchanged. New `WorkspaceConfig::resource_limits()` maps the two fields onto `bridge::ResourceLimits`, and new `Translator::with_resource_limits` builder wires the resolved limits into `serve()`'s `Translator` construction alongside the existing `with_extensions` builder — the two builders now read each other's already-set field when rebuilding `document_tracker`, so they can be called in either order without one silently discarding the other's effect. `Error::DocumentLimitExceeded`/`FileSizeLimitExceeded` messages gained a static hint pointing at the relevant config field. Documented under "Workspace Section" in `docs/user-guide/configuration.md`. Note: `bridge::ResourceLimits` is now re-exported from `bridge` (previously private to `bridge::state`), which as a side effect makes the already-`pub` `DocumentTracker::new` constructible from outside the crate for the first time — this narrows the rationale given in the `DocumentState` encapsulation entry below (#304), which assumed `ResourceLimits`'s privacy made `DocumentTracker` uninstantiable externally; `DocumentState`'s own field privacy and invariant-enforcing methods are unaffected. (#315)

- **`scripts/install.sh` and `scripts/install.ps1`** — one-command installers for Linux/macOS (`curl -fsSL .../install.sh | sh`) and Windows (`irm .../install.ps1 | iex`). Both detect OS/architecture, resolve the latest (or a pinned `MCPLS_VERSION`/`-Version`) GitHub Release via the `/releases/latest/download/` convention, verify the published SHA256 checksum before extracting, and install `mcpls` to `~/.local/bin` (`$HOME\.local\bin` on Windows) without requiring `sudo`. `install.sh` is POSIX `sh` and shellcheck-clean; a `shellcheck` CI job lints it, gated by a new `detect-changes` `scripts` output (`scripts/**`, `.github/workflows/ci.yml`) so it only runs when those paths change. The `security` (cargo-deny) job is now likewise gated on the existing `run-full-ci` output, so a docs-only or scripts-only change no longer triggers a full dependency/license audit. README's Installation section now documents both scripts as the primary install method, keeps `cargo install mcpls` as an alternative, and fixes the pre-built-binaries table to the real target-triple archive names produced by `release.yml` (the previous table referenced stale/nonexistent names, including a musl build that has never been produced by CI). (#288)

- **`skills/mcpls/` Agent Skill** — a spec-compliant [Agent Skill](https://agentskills.io/specification) (`SKILL.md` + `references/configuration.md`) teaching an AI coding agent to install mcpls, choose CLI flags/`MCPLS_*` environment variables, register mcpls with an MCP client, and write `mcpls.toml`, including the per-platform config-path table, the project-config trust model, and the `--listen`/`transport-http` feature-gate asymmetry. (#252)
- **`ToolAnnotations` (`readOnlyHint`, `destructiveHint`, `idempotentHint`) plus top-level `Tool.title` on all 20 `#[tool]` definitions** in `mcp/server.rs` — MCP clients can now use these hints to decide when to skip confirmation dialogs. All 20 tools are marked `readOnlyHint=true`: mcpls has no write-back path today, so even `rename_symbol`, `format_document`, and `get_code_actions` only return a proposed edit rather than applying one — revisit their classification if a write-back path is added. Superseded by #301 below, which moves these per-tool declarations to a single central pass. (#136)
- **Shared `PositionParams`/`RangeParams` structs** in `mcp/tools.rs`, embedded via `#[serde(flatten)]` in the eleven tool-parameter structs that previously repeated the `file_path`/`line`/`character` trio or the `start_line`/`start_character`/`end_line`/`end_character` quad verbatim. The MCP wire format (flat JSON) and generated JSON schema are unchanged. (#235)
- **`LspServerConfig::request_timeout_seconds`** — per-request LSP timeout, configurable per server and separate from the handshake-only `timeout_seconds`. Defaults to 30s (bit-identical to the previous hardcoded behavior). Bounds a single request attempt, not a whole tool call: on a `-32802` (`ServerCancelled`) response, `LspClient::request` retries up to 4 attempts total, so the worst-case latency for one tool call is `4 * request_timeout_seconds + 3.5s`. `LspClient::request_timeout()`/`completion_timeout()` accessors expose the effective value; `completion_timeout()` clamps to at most 10s regardless of the configured value — an explicit MVP ceiling, not an oversight. See `docs/user-guide/configuration.md#request_timeout_seconds`. (#267)
- **`Error::CapabilityNotSupported`** — new `Error` variant returned when the LSP server routed for a request does not advertise the `ServerCapabilities` field a capability-gated tool needs. (#240)
- **In-band notice when a project-local `mcpls.toml` is ignored as untrusted** — `ServerInfo.instructions` (`McplsServer::get_info`) now appends a note when a CWD-discovered `./mcpls.toml` was skipped because it wasn't trusted, so MCP clients that swallow stderr (where the existing `tracing::warn!` goes) can still see the ignore decision and act on it. New `ServerConfig::project_config_ignored` field (load-time metadata, not TOML-configurable) carries the signal from `ServerConfig::load_with_trust` through to the MCP layer. (#248)
- **`list_resources` pagination** — the resource list handler now returns at most `RESOURCE_PAGE_SIZE` (100) resources per call, using `PaginatedRequestParams.cursor`/`ListResourcesResult.next_cursor` for a client to page through the rest, instead of always returning every open document in one response — previously an unbounded list could exceed transport buffer limits (especially over stdio) on large workspaces. The cursor is an opaque page-start index over the open-document paths sorted deterministically for the call; a malformed cursor is rejected with an error, and a well-formed but stale/out-of-range one (e.g. documents closed between calls) yields an empty final page rather than an error. Note: the cursor indexes position, not document identity — a document closing below the cursor between calls can shift a later entry out of the next page. (#133)
- **Automatic LSP server respawn on crash** — `Translator` now detects when a routed LSP server's child process has exited and transparently respawns and re-initializes it before resolving the next tool call for that server, instead of leaving the session degraded until mcpls itself is restarted. Concurrent callers that observe the same dead server single-flight on a per-server lock so only one respawn happens; any requests still parked on the old connection are failed immediately instead of waiting out their own timeout. A crash-looping server backs off exponentially (1s up to 30s) instead of retrying on every tool call — including the more realistic "starts, initializes, then dies again a moment later" loop, not just an outright spawn failure. New `LspServer::has_exited`, `DocumentTracker::forget_server` (resets per-server document sync state; the commit is checked against a per-server sync generation while still holding the document lock, so an in-flight sync against the old connection can never land after a concurrent respawn clears it), and `Translator::with_notification_cache` (lets the respawn path invalidate the crashed connection's cached diagnostics — triggered only when the crashed server was the diagnostics route for its language, not for a non-route server like a dedicated hover server; note that the clear itself is currently workspace-wide across *all* languages, not scoped to just the crashed one, since the diagnostics cache has no per-language clear yet — a crashed rust-analyzer also clears a healthy pyright's cached entries, though `handle_diagnostics`'s authoritative pull path is unaffected, only the cached-only path degrades until that server republishes). A respawned server's own push notifications are drained and discarded rather than reconnected to the existing notification pump — diagnostics push does not resume for it until the whole mcpls process restarts, a known scope trade-off. New `Error::ServerUnavailable` variant distinguishes "respawn could not proceed" (no config registered, or backing off) from a plain `Error::ServerTerminated`. (#249)

### Changed

- **`rmcp` bumped from 3.0.0 to 3.1.0.** Breaking-for-affected-clients: `transport-http`'s stateless (non-`initialize`) POST handling now unconditionally rejects a `/mcp` request carrying `MCP-Protocol-Version: 2026-07-28` or later that omits `_meta.protocolVersion`/`_meta.clientCapabilities` from the request body, returning `HTTP 400` / JSON-RPC `-32602` where 3.0.0 accepted it; this check is not gated by `rmcp`'s new `stateless_protocol_metadata_required` option, which mcpls does not set (default `false`). Scope: only a hand-rolled or non-`rmcp` HTTP client sending a `2026-07-28`+ protocol header without `_meta` is affected — `rmcp`-based clients at that protocol version already attach `_meta`, `2025-11-25` and earlier protocol headers are unaffected, and `transport-http` is an opt-in, off-by-default feature. (#296)
- **`NotificationCache::get_logs`/`get_messages` renamed to `logs`/`messages`** — drops the redundant `get_` prefix; `get_diagnostics(&self, uri: &str)`, a keyed lookup rather than a plain accessor, is unchanged. BREAKING CHANGE: any caller of `NotificationCache::get_logs`/`get_messages` must switch to `logs`/`messages`. (#293)
- **`DocumentState`'s six fields (`uri`, `language_id`, `version`, `content`, `disk`, `synced`) are now private** — internal encapsulation improvement, not an externally-reachable breaking change: `DocumentTracker::new`'s only parameter, `ResourceLimits`, is not re-exported outside `bridge::state`, so no code outside that module could construct a `DocumentTracker` (and therefore never obtain a `DocumentState`) either before or after this change. Previously the type had no constructor and let any caller writing a struct literal inside `bridge::state` violate its documented invariants (monotonic `version`, `disk` provenance, per-server `synced` tracking) by touching fields directly; those invariants are now enforced by the type itself, via internal methods (`apply_local_edit`, `commit_reload`, `set_disk`, `mark_synced`, `forget_server`) rather than documentation alone. Read access is now via `#[must_use]` getters: `uri()`, `language_id()`, `version()`, `content()`, `synced_version(&ServerId) -> Option<i32>` (there is no public `disk()`, since it would leak the crate-internal `DiskSync` type). (#304)
- Sort `[workspace.dependencies]` in root `Cargo.toml` alphabetically (#232)
- **`bridge::translator`'s fixed `DEFAULT_LSP_TIMEOUT`/`COMPLETIONS_LSP_TIMEOUT` constants (added in #231 below) removed** in favor of the new per-server `request_timeout_seconds` config field (see Added) — all 17 call sites now read `client.request_timeout()`/`client.completion_timeout()`. Breaking change: `LspServerConfig` gained a field, so existing `LspServerConfig { .. }` struct-literal construction (not behind `#[non_exhaustive]`) must add `request_timeout_seconds`. Also breaking: `ServerConfig::validate()` now rejects `timeout_seconds == 0` in addition to the new `request_timeout_seconds == 0` check — no working config could previously set `timeout_seconds` to 0 (it made `initialize` fail instantly), so no functioning setup is affected. (#267)
- **Shared `DEFAULT_LSP_TIMEOUT` constant** — the 16 handler methods in `bridge::translator` that each duplicated `Duration::from_secs(30)` now share one module-level constant; `get_completions`'s intentionally shorter timeout is now the named `COMPLETIONS_LSP_TIMEOUT` constant. No behavior change. Superseded by #267 above, which replaces both constants with the configurable `request_timeout_seconds`. (#231)
- **`read_resource` response shape distinguishes untracked from tracked-but-clean diagnostics** — Breaking change: the response, previously `null | {"uri": ..., "version": ..., "diagnostics": [...]}` (a direct serialization of the internal cache entry), is now always an object: `{"tracked": bool, "version": number | null, "diagnostics": [...]}`. `tracked` lets a client tell "mcpls has no information about this file" (`tracked: false`, always paired with `diagnostics: []`) apart from "mcpls has information about this file, whether clean or not yet analyzed" (`tracked: true, diagnostics: []`) — previously both serialized as `null` and were indistinguishable. `tracked` is `true` when the file is currently open (`Translator::is_document_open`) *or* the diagnostics cache already holds an entry for it — not open-state alone, since an LSP server can publish diagnostics for a file mcpls never explicitly opened (e.g. one rust-analyzer analyzes transitively), and the response must never claim `tracked: false` while still returning that file's real diagnostics. `version` (the document version diagnostics were computed against — the client's staleness signal) is carried over unchanged; `uri` is dropped, since the caller already supplied it in the request. (#132)
- Regression test pinning RFC 3986 §2.2 percent-encoding of `[`, `]`, `^`, `|`, `{`, `}`, and backtick in the `try_path_to_uri`/`encode_rfc3986_path_chars` `file://` URI conversion; confirms the `url` crate already encodes `{`, `}`, and backtick, so no code change was needed for those three. Scope: covers `file://` URI conversion only — `bridge::resources`'s separate `lsp-diagnostics://` URI construction does not call `encode_rfc3986_path_chars` and is not covered here. (#168)
- Unit tests for `LspClient::should_retrigger` and its wiring into the `ServerCancelled` (-32802) retry loop: full retry exhaustion returns the original error, `retriggerRequest: false` returns immediately without retrying, and a cancelled-then-successful retry resolves normally. (#161)
- **`HttpConfig` gains request body and session limits** — Breaking change: HTTP transport now caps POST request body size (`413 Payload Too Large` on overflow, wired into `rmcp`'s built-in body-size enforcement) and concurrent HTTP sessions. The session cap is a hard bound enforced atomically at session creation by a semaphore-backed `SessionManager` wrapper (not inferred from request headers, which cannot reliably distinguish session-creating requests across `rmcp`'s legacy and stateless protocol paths); requests rejected once the cap is reached receive `429 Too Many Requests` with a `Retry-After` header. `HttpConfig` gains a `new(bind, path)` constructor plus `with_max_request_body_bytes`/`with_max_concurrent_sessions` builders and is now `#[non_exhaustive]`; existing `HttpConfig { .. }` struct-literal construction must switch to `HttpConfig::new(..)`. (#243)
- **`config::ToolRouter::resolve_any` signature** — Breaking change: now returns `Result<&ServerId, config::NoServerReason>` instead of `Option<&ServerId>`, and no longer falls back to an arbitrary "first server at all" when neither an explicit claimer nor a catch-all exists for the requested tool — doing so could silently forward a tool to a server whose `handles` list had explicitly declined it. New `config::NoServerReason` enum (`NothingRegistered` / `NoClaimant`) reports why. (#242)
- **`Error` API** — New variants `Error::NoServerForWorkspaceTool { tool }` and `Error::WorkspaceServersInitializing`, the language-less counterparts of `NoServerForTool`/`ServerInitializing` used by workspace-wide tools. `Error` remains `#[non_exhaustive]`. (#242)
- **`bridge::state::path_to_uri` signature** — Breaking change: now returns `Result<Uri, Error>` instead of panicking on failure. (#234)
- **Spawned LSP servers no longer inherit mcpls's full environment** — Breaking change: previously `LspServer::spawn` called `tokio::process::Command::new` with no `.env_clear()`/`.env()`/`.envs()`, so every LSP server process (and every tool *it* invokes, e.g. rust-analyzer's `cargo`/`rustc`/`build.rs` children) inherited the entire parent environment by default; separately, the `env` field on `[[lsp_servers]]` config entries was parsed but never applied (dead code). `spawn` now clears the child's environment and passes through only a minimal allowlist — `PATH`, `HOME`, `USERPROFILE`, `TMPDIR`/`TEMP`/`TMP` on every platform, plus `SystemRoot`, `SystemDrive`, `windir`, `APPDATA`, `LOCALAPPDATA`, `ProgramData`, `ProgramFiles`, `COMSPEC`, `PATHEXT`, `NUMBER_OF_PROCESSORS`, `USERNAME` on Windows — for variables actually present in the parent process, then applies `[lsp_servers.env]` on top so configured entries can override the passthrough. If your server relies on an inherited variable outside this allowlist (proxy settings, `SSH_AUTH_SOCK`, toolchain env like `DATABASE_URL`/`LIBCLANG_PATH` read by a `build.rs`, custom `PATH` entries, etc.), add it explicitly under that server's `[lsp_servers.env]` in `mcpls.toml` — see `docs/user-guide/configuration.md#env`. This closes a real information-disclosure risk: any secret or token present in mcpls's own environment was previously leaked to every third-party LSP binary, whether or not it had a legitimate need for it. (#236, #246, #247)
- **Capability-gated tool dispatch** — every tool with a corresponding optional `ServerCapabilities` field now checks it before dispatching: `get_hover` (`hoverProvider`), `get_definition` (`definitionProvider`), `get_references` (`referencesProvider`), `rename_symbol` (`renameProvider`), `get_completions` (`completionProvider`), `get_document_symbols` (`documentSymbolProvider`), `format_document` (`documentFormattingProvider`), `workspace_symbol_search` (`workspaceSymbolProvider`), `get_code_actions` (`codeActionProvider`), `prepare_call_hierarchy`/`get_incoming_calls`/`get_outgoing_calls` (`callHierarchyProvider`), `get_signature_help` (`signatureHelpProvider`), `go_to_implementation` (`implementationProvider`), `go_to_type_definition` (`typeDefinitionProvider`), and `get_inlay_hints` (`inlayHintProvider`) — returning `Error::CapabilityNotSupported` instead of sending a request the server never claimed to support. `get_diagnostics` is deliberately left ungated, since it already falls back to the push-notification cache on error. For the six handlers that open a document, the check now runs before `textDocument/didOpen` is sent, so a rejected server never observes the open notification. The check is based solely on the `ServerCapabilities` snapshot taken during `initialize` — a server that only advertises a capability later via dynamic `client/registerCapability` will still be rejected as unsupported. (#240)
- **`mcp::server` tool handlers deduplicated** — the repeated `Result<T> -> Result<String, McpError>` mapping in every `#[tool]` handler is now a single shared `to_tool_result` helper; no behavior change. (#230)
- **`McplsServer::new` / `BridgeContext::new` signatures** — Breaking change: both now take an additional `project_config_ignored: bool` parameter, used to surface the untrusted-project-config notice above. `ServerConfig` (not `#[non_exhaustive]`) also gains the `project_config_ignored` field, breaking any downstream struct-literal construction. Acceptable pre-1.0. (#248)
- **Duplicate `ServerId` startup error now names the conflicting `[[lsp_servers]]` entries by `command`/`args`** instead of repeating the shared `ServerId` string for both halves, which previously gave no way to tell two conflicting entries apart. Deliberately does not print a positional index — `ToolRouter::from_configs` only sees the post-heuristics subset applicable to a given workspace, not the raw `[[lsp_servers]]` array, so an index would usually name the wrong TOML entry. (#237)
- **`NotificationCache::store_diagnostics` signature** — Breaking change: now takes a `&ServerId` as its first parameter, so diagnostics are tracked per owning server (see the per-server cache fairness fix below). (#266)
- **`serve`/`serve_with` now validate caller-supplied `ServerConfig`s** — Breaking change: previously `ServerConfig::validate()` only ran on the TOML-loading path (`load`/`load_from`), so a `ServerConfig` built programmatically by a library embedder skipped validation entirely and only surfaced misconfiguration later as silent accessor-level clamping (e.g. `LspClient::request_timeout()`). `serve_with` (and `serve`, which delegates to it) now call `validate()` unconditionally, so an invalid caller-supplied config (empty `command`/`language_id`, zero `timeout_seconds`/`request_timeout_seconds`, empty or duplicate-tool `handles`) is rejected up front with the same `Error::InvalidConfig` the TOML path already returns. A config that was previously accepted silently by `serve`/`serve_with` despite failing these checks will now return an error instead. (#282)
- **`ServerInitConfig` gains a `position_encodings` field** — carries the configured position-encoding preference order into `LspServer::spawn`'s `initialize` handshake (see Fixed below). Breaking change: existing `ServerInitConfig { .. }` struct-literal construction (not behind `#[non_exhaustive]`) must add `position_encodings`. Also breaking: `ServerConfig::validate()` now rejects an empty `workspace.position_encodings` list or any value other than `"utf-8"`/`"utf-16"`/`"utf-32"` — a config that previously left this garbage had it silently ignored; it now fails to load. (#287)
- **`bridge::translator` position-conversion helpers are now `async`** — Breaking change: `EncodingCtx`'s `to_lsp`/`to_mcp`/`normalize_range`/`denormalize_range`, roughly twenty `Translator` handler/helper methods that call them, and `diagnostics_from_cache_entry`/`merge_diagnostics` all gained `async`, needed to `.await` the disk-read fallback used by the negotiated-encoding fix below. No MCP tool's external request/response shape changed. Acceptable pre-1.0. (#290)
- **`mcp::server`'s per-tool `annotations(...)` blocks replaced by a single central pass** — the identical `read_only_hint = true, destructive_hint = false, idempotent_hint = true` triple, previously repeated on all 20 `#[tool(...)]` attributes, is now applied once by `McplsServer::tool_router()`, which retags the impl block `#[tool_router(router = declared_tool_router)]` and fills in any route missing `annotations` via `ToolAnnotations::from_raw`. A tool that declares its own `annotations(...)` keeps them. No client-visible change: the resulting `Tool` values are byte-identical to the previous per-tool declarations (pinned by a new golden-snapshot test, `tool_surface.json`). Also collapsed the redundant `let result = { ... }; to_tool_result(result)` two-statement pattern in 19 of the 20 handlers down to a single `to_tool_result(...)` expression; `get_cached_diagnostics` keeps its `let` binding since its body is a multi-arm `match`, not a single expression. (#301)
- **`mcp::tools`'s six position-only parameter wrappers collapsed into `PositionParams`** — `HoverParams`, `DefinitionParams`, `SignatureHelpParams`, `GoToImplementationParams`, `GoToTypeDefinitionParams`, and `CallHierarchyPrepareParams` each wrapped `PositionParams` with `#[serde(flatten)]` and added nothing: `rmcp`'s schema validation already strips the top-level `title`/`description` these wrappers carried before it reaches an MCP client, so the six were structurally identical to `PositionParams` itself. The six corresponding `#[tool]` handlers (`get_hover`, `get_definition`, `get_signature_help`, `go_to_implementation`, `go_to_type_definition`, `prepare_call_hierarchy`) now take `Parameters<PositionParams>` directly. No client-visible schema or wire-format change. (#302)
- **`bridge::translator.rs` split into `bridge/translator/` submodules** — the single 7100+ line file (setup/lifecycle, all 20 tool handlers, DTOs, and their tests) is now `mod.rs` (the `Translator` struct and setup/lifecycle methods) plus twelve sibling modules grouped by domain (`clock`, `respawn`, `routing`, `dto`, `encoding_ctx`, `navigation`, `diagnostics`, `edits`, `symbols`, `assist`, `call_hierarchy`, and a shared `testing` fixture module), matching the existing per-file test convention used by `bridge::state`/`bridge::notifications`/`bridge::encoding`. Pure code motion — `bridge::translator`'s public re-export surface (`bridge/mod.rs`'s `pub use translator::{...}` block) and every `Translator` method signature are unchanged. (#300)
- **Respawn-backoff bookkeeping now goes through an injectable `Clock`** — `Translator::respawn_if_dead` and its backoff helpers (previously hardcoded to `std::time::Instant::now()`) now read time through a new `bridge::translator::clock::Clock` trait, defaulted to `SystemClock` in production. No production behavior change; this is a test-only seam (`Translator::with_clock`, `#[cfg(test)]`) that lets backoff-window tests advance a `FakeClock` deterministically instead of relying on real sleeps or incidental timing. Also switches the two call sites that used `Instant::elapsed`/`duration_since` directly to `saturating_duration_since`, for explicitness at the injection seam now that the clock reading is no longer guaranteed to be `SystemClock`; behavior is unchanged (`elapsed`/`duration_since` and `saturating_duration_since` are equivalent on current Rust). (#292)
- **`config::server`'s builtin `LspServerConfig` constructors deduplicated** — extracted a private `builtin()` helper for the six fields (`env`, `initialization_options`, `timeout_seconds`, `request_timeout_seconds`, `name`, `handles`) previously repeated verbatim across all six built-in language constructors (`rust_analyzer`, `pyright`, `typescript`, `gopls`, `clangd`, `zls`); only the per-language values remain at each call site. No behavior change. (#316)
- Bump rmcp from 2.2.0 to 3.0.0
- Bump toml from 1.1.3+spec-1.1.0 to 1.1.4+spec-1.1.0
- CI: bump actions/checkout from 7.0.0 to 7.0.1
- CI: bump actions/labeler from 6 to 7
- CI: bump cargo-bins/cargo-binstall from 1.21.0 to 1.21.1
- CI: bump lewagon/wait-on-check-action from 1.8.1 to 1.9.0

### Removed

- **`mcpls_core::mcp::{HoverParams, DefinitionParams, CallHierarchyPrepareParams}`** — Breaking change: removed along with the other three position-only wrapper structs described above (`SignatureHelpParams`, `GoToImplementationParams`, `GoToTypeDefinitionParams` were never re-exported from `mcp::mod`). Use `mcpls_core::mcp::PositionParams` directly. No deprecation shim, per pre-1.0 policy. (#302)

### Security

- **Explicit size caps added on config-file reads, cached LSP notification data, MCP tool string params, and LSP error messages forwarded to callers** — several inputs were previously bounded only by an outer transport/protocol limit (or not bounded at all), each a defense-in-depth gap found during a security audit:
  - `ServerConfig::load_from` now reads the config file through a bounded `Read::take(MAX_CONFIG_FILE_BYTES + 1)` and rejects it with `Error::FileSizeLimitExceeded` (8 MiB cap) if that limit is exceeded, instead of calling `std::fs::read_to_string` with no upper bound. A bounded read, not a `std::fs::metadata` size pre-check, is required: `metadata().len()` reports `0` for character devices, FIFOs, and many procfs entries regardless of how much data they can actually produce (e.g. `/dev/zero`), so a pre-check alone can be bypassed by a path pointing at one. (#309)
  - `rename_symbol`'s `new_name` MCP parameter is now capped at 1000 bytes and `get_completions`'s `trigger` at 8 bytes (`Error::InvalidToolParams` on overflow), matching the existing cap already in place on `workspace_symbol_search`'s `query`. (#309)
  - `NotificationCache::store_log`/`store_message` now truncate each cached message to 256 KiB via a new shared `truncate_string` helper (`crate::util`), and `store_diagnostics` truncates each diagnostic's `message` field the same way, then additionally bounds the *whole* diagnostics list to 1 MiB of serialized JSON via `cap_diagnostics_entry_size` — a per-message cap alone does not bound a `Vec<LspDiagnostic>`'s length or its several other free-form/arbitrary-JSON fields (`source`, `code`, `code_description`, `related_information`, `data`, `tags`), so a hostile server could still publish e.g. 100k small diagnostics, or one diagnostic with a multi-MiB `data` blob or `source` string, without ever exceeding the per-message cap. `cap_diagnostics_entry_size` guarantees this bound with a final, unconditional check rather than assuming its field-specific mitigations (severity-preferential truncation to the largest fitting prefix via binary search for many diagnostics — not a lossy, severity-blind flat halve; dropping opaque fields and truncating `source`/`code` for one still-oversized diagnostic) cover every case, logs a `tracing::warn!` whenever it drops a diagnostic or a `data`/`code_description`/`related_information` field (the latter can silently break a later `textDocument/codeAction` request's quick fix, per the LSP spec's `data` round-trip contract) so the degradation is visible rather than silent, and skips the full JSON-serialization pass it would otherwise need on every `publishDiagnostics` (a hot path) via a conservative cheap size estimate whenever no diagnostic carries `data`/`code_description`/`related_information`/`tags` — that estimate multiplies each string field's raw byte length by a worst-case JSON-escaping factor of 6 (a control character like NUL costs 6 bytes as `\u00XX` once encoded) rather than summing raw lengths directly, since the latter could undercount an escape-heavy message enough to let an oversized entry skip the real check entirely. The existing `MAX_LOG_ENTRIES`/`MAX_SERVER_MESSAGES`/`MAX_DIAGNOSTIC_ENTRIES` caps bound entry *count* only, not the byte size of any single entry. (#311)
  - `LspClient`'s handling of a JSON-RPC error response from a spawned LSP server now truncates the message forwarded to the MCP caller in `Error::LspServerError` to 4 KiB, instead of sending the full unbounded `error.message` — previously only the separate, much shorter (200-byte) log-line truncation existed, and the caller-facing message was unbounded. (#313)

### Fixed

- **`run_stdio` registered its `SIGTERM`/`SIGINT` handler too late to catch a signal sent early in startup** — `serve_with` previously ran config validation, workspace-root heuristics, and `spawn_lsp_servers_background` (which spawns LSP child processes concurrently) before `run_stdio` ever registered a signal handler, and `run_stdio` itself only did so *after* `mcp_server.serve(..)`'s MCP `initialize` handshake resolved — `rmcp`'s `serve(..)` awaits the client's first message internally, so a signal arriving at any point up to and including that wait fell through to the OS's default disposition (immediate termination, skipping `Translator::shutdown_servers` and risking an orphaned LSP child process mid-spawn; the exact failure mode #270 was filed to prevent). New `ShutdownSignal` type is now constructed once, as the first statement in `serve_with`, before any of that startup work, and moved by value into whichever transport runs; `run_stdio` races it against the handshake itself, then reuses the same instance in its existing post-handshake `select!`. Also fixed a related gap introduced while designing the reused handle: `SIGINT` was previously re-registered via `tokio::signal::ctrl_c()` on every wait (a fresh one-shot listener each time), which silently lost a signal delivered while a different `select!` branch was being polled — `ShutdownSignal` now holds a persistent listener per signal kind (`SIGTERM` and `SIGINT` on Unix via `tokio::signal::unix::signal`, `Ctrl-C` on Windows via the persistent `tokio::signal::windows::ctrl_c()` stream) for its entire lifetime instead. (#318)
- **`MCPLS_LOG_JSON`/`MCPLS_TRUST_PROJECT_CONFIG` rejected common boolean env-var spellings** — both flags are declared as plain `bool` fields with clap's `env` attribute, whose derived value parser is `str::parse::<bool>()`, accepting only the exact lowercase literals `"true"`/`"false"`. Any other common convention (`1`/`0`, `yes`/`no`, `Y`/`N`, `on`/`off`, uppercase `TRUE`/`FALSE`) caused clap to print a parse error and exit nonzero before `logging::init` or anything else ran — no LSP servers spawned, no MCP server started, nothing logged. A new `parse_bool_flag` value parser, applied to both fields via `#[arg(value_parser = ...)]`, now accepts `1`/`0`, `true`/`false`, `yes`/`no`, `y`/`n`, and `on`/`off`, case-insensitively; the `--log-json`/`--trust-project-config` CLI flags themselves are unaffected (still bare, no-value flags). Any other value is still a clear parse error at startup. (#295)
- **mcpls did not exit on `SIGTERM`/`SIGINT` while a stdio MCP client kept its stdin write end open** — `rmcp::transport::stdio()` is backed by `tokio::io::stdin()`, which internally parks an uncancellable `spawn_blocking` thread in a raw `read()` syscall; `#[tokio::main]`'s generated wrapper blocks in `Runtime::drop` waiting for that thread once `main`'s body returns, even though all real shutdown work (LSP server teardown, log flush) had already completed by then. `main` now calls `std::process::exit` as its final step instead of returning normally, terminating immediately once `run().await` resolves and bypassing the blocking-pool wait. `main`'s signature changed from `-> std::process::ExitCode` (added in #279) to `()`; not a breaking change for library embedders — a binary's `main` signature is not part of `mcpls-core`'s public API, and the resulting exit codes (0/1) are unchanged. Scoped to `crates/mcpls-cli/src/main.rs` only — `mcpls-core`'s `serve`/`serve_with`/`shutdown`/`run_stdio` are unaffected and keep normal `Result`-returning semantics for library embedders; their doc comments now carry a "Shutdown" note (and updated examples) warning embedders of the same `process::exit` requirement under the stdio transport. Also fixed: `await_lsp_init_handle`'s timeout branch called `JoinHandle::abort()` without a subsequent await, so on a `SIGTERM` arriving mid-`spawn_batch` (before any server registers), `process::exit` could now run before the runtime dropped the aborted task's locals — including not-yet-registered LSP `Child` handles relying on `kill_on_drop` — orphaning those processes (the failure mode #270 guards against). `abort()` is now followed by a bounded (1s) re-await of the same handle so that drop happens before `main` exits. (#308)
- **`workspace.position_encodings` was parsed but never consumed** — the configured preference order was previously dead: `LspServer::spawn`'s `initialize` handshake always offered a hardcoded `["utf-8", "utf-16"]` regardless of what `mcpls.toml` set. It is now sent as `capabilities.general.positionEncodings` in the configured order (see the accompanying breaking changes under Changed above). Note this only changes which encodings mcpls *offers*; the encoding a server actually negotiates is still not consumed downstream of the handshake (tracked separately in #290). (#287)
- **`LspServer::position_encoding()` was computed but never consumed** — the encoding actually negotiated with an LSP server during `initialize` was recorded but every MCP↔LSP position conversion in `bridge::encoding`/`bridge::translator` still assumed a fixed encoding regardless of it. This was not a rare edge case: under mcpls's own `capabilities.general.positionEncodings` offer order (see #287 above), UTF-8 is empirically the *default* negotiated encoding for both rust-analyzer and clangd, so any non-ASCII line on either server could silently produce wrong columns. Position conversions now resolve the real negotiated encoding per LSP server via a new `EncodingCtx` and derive UTF-8/UTF-16/UTF-32 column offsets from the actual line text — preferentially from `DocumentTracker`'s in-memory state for a tracked document (the exact content mcpls has sent that server via `didOpen`/`didChange`), falling back to an async disk read for a referenced-but-untracked file (e.g. a cross-file `references`/`rename` result). Line-text lookups guard against splitting a multi-byte UTF-8 character, which previously could panic; a malformed or out-of-range character offset now falls back to the original, unconverted value with a `tracing::warn!` instead of panicking or erroring. (#290)
- **`--log-json`/`MCPLS_LOG_JSON` was parsed but never consumed** — the flag was defined in `Args` and the `json` feature of `tracing-subscriber` was already enabled, but `logging::init` always built the compact human-readable `fmt` layer regardless of its value. `logging::init` now takes the flag and selects the JSON `fmt` layer when set. Also fixed: on a fatal startup/runtime error, `main` previously returned `Result<()>` and let Rust's default `Termination` impl print the error via `Debug` directly to stderr, bypassing the tracing subscriber (and `--log-json`) entirely; `main` now returns `std::process::ExitCode` and logs fatal errors through `tracing::error!` before exiting, so crash output is JSON too when `--log-json` is set. (#279)
- **macOS default config path documented incorrectly** — the rustdoc comment on `ServerConfig::load_from`, `README.md`, `crates/mcpls-cli/README.md`, `docs/user-guide/configuration.md`, `docs/user-guide/getting-started.md`, `docs/user-guide/installation.md`, `docs/user-guide/troubleshooting.md`, the `--config` flag's `--help` text, and `skills/mcpls/SKILL.md` all stated or implied that mcpls reads `~/.config/mcpls/mcpls.toml` on macOS (the Linux XDG path); mcpls actually resolves the platform config directory via `dirs::config_dir()`, which on macOS is `~/Library/Application Support/mcpls/mcpls.toml` — the Linux path is never read there. Following the old docs verbatim would have a user or agent write a config mcpls silently never loads. (#280)
- **stdio transport now handles SIGINT/SIGTERM and shuts down spawned LSP servers gracefully** — `run_stdio`, the default transport used by every stdio-based MCP client, previously installed no signal handler at all, so an uncaught SIGINT/SIGTERM bypassed `kill_on_drop` and orphaned every spawned LSP child process; `run_http` already handled signals but, like the clean stdin-EOF exit path, never invoked the LSP-level graceful `shutdown`/`exit` handshake (`LspServer::shutdown()` was previously dead code outside tests). Both transports now share signal-handling logic, and `serve_with` calls a new `Translator::shutdown_servers()` after the transport future resolves — regardless of whether that was a signal, stdin EOF, or HTTP's own shutdown — which drains and gracefully shuts down every registered `LspServer` concurrently, with a bounded per-server grace period before falling back to `kill_on_drop`. `run_http`'s graceful shutdown wait is now itself bounded so a stuck connection can't block LSP cleanup indefinitely. Known limitation: this does not cover process termination via an uncaught panic under `panic = "abort"` (`[profile.release]`), since no `Drop` runs on that path — a real fix needs process-group isolation, which is out of scope here. (#241)
- **Background LSP init task's `JoinHandle` is no longer dropped on shutdown** — `spawn_lsp_servers_background` (spawned by `serve_with` so slow-initializing servers, e.g. `OmniSharp` on a large Unity solution, don't block the MCP handshake) discarded the `tokio::spawn` `JoinHandle`, so a panic inside `LspServer::spawn_batch`, `register_servers`, or a diagnostics pump task was silently swallowed — the server kept running with tools stuck returning `ServerInitializing` forever, with no log line or error surfaced. `spawn_lsp_servers_background` now returns the `JoinHandle`, and the new `shutdown`-internal `await_lsp_init_handle` helper awaits it (after `Translator::shutdown_servers`) with a bounded 5s timeout: a panic is now logged at `error` level, and a timeout logs a warning and calls `JoinHandle::abort()` so the task is actually stopped rather than merely detached and left running. (#196)
- **HTTP transport startup warning gave inverted authentication guidance** — the non-loopback bind warning previously read "...ensure no authentication is required", which could be misread as instructing operators to confirm auth is *not* needed. mcpls performs no authentication on any transport; the message now tells operators to put such deployments behind a reverse proxy that enforces authentication. (#233)
- **`config::mod` CWD-mutating tests could leave the process working directory changed after a mid-test panic** — added a `CwdGuard` RAII helper that restores the original directory on drop, not only on the successful path, alongside the existing mutex serialization against concurrent CWD use. (#238)
- **`LspClient::request` leaked its `pending_requests` entry on timeout** — a timed-out request never removed its slot from the shared pending-requests map, so a server that stalled (without fully crashing) would accumulate one leaked entry per timed-out call for the life of the connection. `LspClient` also gained `fail_pending_requests`, used by the respawn path above to fail stragglers immediately rather than leaving each to time out on its own. (#239)
- **`workspace_symbol_search` now fails with a specific error instead of silently guessing a server when nothing claims it** — previously, when no server explicitly listed `workspace_symbols` in its `handles` and no catch-all existed, the request was silently forwarded to an arbitrary configured server anyway (one that had explicitly declined the tool via `handles`), or — if truly nothing was registered — reported the generic `Error::NoServerConfigured`, indistinguishable from a workspace with no LSP server at all. It now returns a precise error in each case: `Error::NoServerForWorkspaceTool { tool }` when a server is running but none claims the tool (fix: add `workspace_symbols` to a server's `handles`, or configure a catch-all), `Error::WorkspaceServersInitializing` when a relevant server is still spawning, or `Error::NoServerConfigured` only when genuinely nothing is registered and nothing is expected to register. (#242)
- **Removed the last panic-on-untrusted-input paths in URI construction** — `bridge::state::path_to_uri` (and `Translator::cached_diagnostics_uri`, `McplsServer::read_resource`/`subscribe`, which call it) previously `.expect()`-panicked if a canonicalized path could not be converted to a `file://` URI; it now returns `Result<Uri, Error>` and every caller propagates the error instead. Defense-in-depth given the workspace's `panic = "abort"` release profile. (#234)
- **Bounded and scoped the diagnostics notification cache** — `NotificationCache::diagnostics` (keyed by document URI) had no entry cap, unlike the already-bounded `logs`/`messages` queues in the same struct, so a spawned LSP server publishing diagnostics for an unbounded number of distinct (including fabricated, non-existent) URIs could grow it without limit. It is now capped at `MAX_DIAGNOSTIC_ENTRIES` (1000) with least-recently-written eviction — a URI re-published on update (e.g. a file being actively edited) moves to the back of the eviction queue (most-recently-written) instead of staying at its original insertion order and being evicted ahead of untouched files. Diagnostics for URIs outside the configured workspace roots are dropped before caching, so a misbehaving server can no longer flush every legitimate entry out with fabricated out-of-workspace URIs; the workspace-root check itself rejects any path containing `.`/`..` components before comparing, since a lexical `starts_with` prefix check alone would accept a crafted `/workspace/../etc/passwd`-style URI as "inside" the workspace root string. (#234)
- **Windows: workspace-root canonicalization silently dropped every diagnostic** — `canonicalize_workspace_roots` used `Path::canonicalize`, which on Windows returns the `\\?\`-prefixed verbatim path form (e.g. `\\?\C:\Users\...`). A URI-derived path from `Url::to_file_path` is never verbatim-prefixed, so the `starts_with` prefix check in `diagnostic_path_in_workspace` could never match on Windows, causing every diagnostic to be treated as out-of-workspace and dropped. Switched to `dunce::canonicalize`, which resolves symlinks identically but returns the ordinary (non-verbatim) path form. New `dunce` dependency (MIT, no transitive dependencies). (#234)
- **`bridge::resources::make_uri` left RFC 3986 §2.2 "other reserved" characters (`[`, `]`, `^`, `|`) unencoded in `lsp-diagnostics://` resource URIs** — paths containing those characters (e.g. Next.js-style dynamic route segments like `[id]` or `[...slug]`) produced non-conformant URIs, unlike `file://` document URIs from `bridge::state::try_path_to_uri`, which already encoded them. `make_uri` now shares `state`'s `encode_rfc3986_path_chars` helper so both URI schemes get identical encoding. (#265)
- **`MAX_DIAGNOSTIC_ENTRIES` was one budget shared across every registered LSP server** — a noisy server publishing diagnostics for many distinct URIs could evict a quiet server's entries even though the quiet server never came close to a reasonable share of the budget. Diagnostics are now tracked per owning server, each with its own static, equal share of the global budget (`MAX_DIAGNOSTIC_ENTRIES` divided evenly by the number of registered diagnostics-route servers, e.g. 1000 → 250 per server in a 4-server workspace), so a noisy server can only evict its own least-recently-written entries once its share is exhausted, never another server's. This is a tradeoff, not a pure capacity win: a single dominant server's effective cache capacity shrinks as more (even idle) diagnostics-route servers register, trading some of that server's headroom for cross-server fairness — the aggregate cache size across all servers no longer grows unbounded with the server count, which the previous shared-budget design did not guarantee either way (it just let one server consume the whole thing). A crashed server's respawn-triggered cache invalidation is likewise now scoped to just that server's own entries via the new `NotificationCache::clear_server_diagnostics`, instead of clearing every server's cache. (#266)
- **Per-server diagnostics cache eviction was a static equal split, not work-conserving** — each server's share was a fixed `MAX_DIAGNOSTIC_ENTRIES / diagnostics_route_count`, so a dominant server (e.g. rust-analyzer in a 4-language workspace) was capped at a quarter of the budget even while the other three registered servers sat idle and used almost none of their own share. `NotificationCache::store_diagnostics` now only evicts once the *aggregate* entry count across every server reaches `MAX_DIAGNOSTIC_ENTRIES`, and then evicts the least-recently-written entry of whichever server holds the most entries relative to its fair share (falling back to the writer's own oldest entry when every server is within its share). A single active server can now use the full aggregate budget while other registered servers are idle, while the #266 guarantee still holds: a noisy server can only ever evict its own entries once the aggregate is full, never a quiet server's that is still within its fair share. This means a dominant server's cached diagnostics can now grow up to 4x larger than its old static 250-entry share (up to the full 1000-entry aggregate cap in the 4-server example above) when other registered servers stay idle — worst-case memory for the cache rises proportionally, since entries have no per-diagnostic size bound. This matches pre-#266 behavior (a single server could already claim the whole shared budget) rather than introducing a new regression. (#276)
- **`LspServerConfig::request_timeout_seconds` and `timeout_seconds` had no upper bound** — a misconfigured or accidentally-typo'd value (e.g. an extra digit) was passed straight into `Duration::from_secs` in `LspClient::request_timeout()` (per-request) and the `initialize` handshake in `lsp::lifecycle` (`timeout_seconds`); tokio's `timeout`/`sleep` fall back to `Instant::far_future()` (~30 years) for astronomically large durations instead of panicking, so the practical effect was an effectively infinite hang against a stalled or slow-to-start LSP server instead of a diagnosable timeout error. `ServerConfig::validate()` now rejects either field above the new `config::MAX_TIMEOUT_SECONDS` (900, i.e. 15 minutes per attempt — `LspClient::request`'s retry loop means the worst-case latency for one tool call, `4 * request_timeout() + 3.5s`, stays within about an hour) with a clear `Error::InvalidConfig`; `LspClient::request_timeout()` and the `initialize` handshake timeout now also clamp to the same ceiling as a last line of defense for caller-built configs that bypass `validate()`. `ServerConfig::validate()` is now `pub`, so a caller building a `ServerConfig` programmatically (not via TOML) can opt into these checks instead of only getting the silent accessor-level clamp; `serve`/`serve_with` do not call it automatically for a caller-supplied config — that remains a known gap, tracked separately. (#273)
- **`LspClient::message_loop_inner` could panic on a non-ASCII LSP error message** — the error-response log line truncated `error.message` (attacker-influenceable: echoed back by the spawned LSP server) with a raw `&message[..200]` byte-index slice, which panics with "byte index 200 is not a char boundary" if byte offset 200 falls inside a multi-byte UTF-8 character; under the workspace's `panic = "abort"` release profile this aborted the whole mcpls process, dropping every LSP session and in-flight MCP tool call rather than just the one failing request. New `LspClient::truncate_error_message_for_log` cuts on the last UTF-8 char boundary at or before `MAX_ERROR_MESSAGE_LOG_BYTES` (200) instead. Only the logged message was affected; `Error::LspServerError` returned to the caller already carried the full untruncated message. (#294)

## [0.3.8] - 2026-07-27

### Added

- **`--trust-project-config` flag / `MCPLS_TRUST_PROJECT_CONFIG` env var** — opt-in gate for loading a `./mcpls.toml` discovered relative to the current directory. New `config::ProjectConfigTrust` enum and `ServerConfig::load_with_trust(trust)`, which `ServerConfig::load()` now delegates to with `ProjectConfigTrust::Untrusted`. (#229)
- **Explicit per-tool routing** — `[[lsp_servers]]` entries gain optional `name` (routing identity, defaults to `language_id`) and `handles` (list of tools this server serves; omitted means catch-all) fields, so two servers can share one `language_id` and each own a distinct subset of MCP tools (e.g. pyright for everything, pylsp for `diagnostics` only). See `docs/user-guide/configuration.md` for the full semantics, including what happens when the routed server fails to spawn. (#174)
- **`config::ToolKind` / `config::ServerId` / `config::ToolRouter`** — new public types: `ToolKind` is the typed enum of every routable MCP tool; `ServerId` is a server's routing identity; `ToolRouter` resolves `(language, tool)` to a `ServerId`, enforces the workspace-scoped routing rules at startup, and rebinds dead routes to a live catch-all (never to a server that explicitly declined the tool) once server registration completes. (#174)
- **Single source of truth for React language-ID variants** — new `config::react_variant_language_id` / `config::base_language_id`, consumed by both `language_id_for_pattern_extension` and the translator's per-file server routing, replacing two independent hardcoded match arms. (#165)
- **`Translator::merge_diagnostics`** — new public function that merges a pull-model (`textDocument/diagnostic`) `DiagnosticsResult` with a cached push-model `DiagnosticInfo` entry, deduplicating cross-model representations of the same diagnostic; used internally by `handle_diagnostics` (see `### Fixed` below). `Position2D`, `Range`, `DiagnosticSeverity`, and `Diagnostic` gained `PartialEq, Eq` derives to support it. (#244)

### Changed

- **`Error` API** — Breaking change: `Error::ServerInitializing` becomes a struct variant carrying `server_id: config::ServerId` (was a `String` language id). New variant `Error::NoServerForTool { language_id, tool }` returned when a language has a configured server but no server claims the requested tool. `ServerSpawnFailure` gains a `server_id: ServerId` field. `Error` remains `#[non_exhaustive]`; downstream exhaustive matches must include a wildcard arm. (#174)
- **`Translator` API** — Breaking change: `lsp_clients`/`lsp_servers` are now keyed by `ServerId` instead of a raw language string; `register_client`/`register_server` take `impl Into<ServerId>`; `set_expected_languages`/`clear_expected_languages` renamed to `set_expected_servers`/`clear_expected_servers` and take `HashSet<ServerId>`; new `with_router`, `rebind_router`, and `is_diagnostics_route` methods. (#174)
- **`DocumentTracker::ensure_open` signature** — Breaking change: now takes an additional `server: &ServerId` parameter and syncs only that server, since a single document can now be routed to more than one LSP server for different tools. `DocumentState` gains a `synced: HashMap<ServerId, i32>` field tracking the last version pushed to each server; existing struct-literal construction must add this field. (#174)
- **`lsp::ServerInitResult.servers`** — Breaking change: keyed by `ServerId` instead of a raw language string; `spawn_batch` now keys each entry by the config's derived `ServerId` (`name` if set, else `language_id`). (#174)
- **Two servers sharing a `language_id` with no disambiguating routing now hard-fails at `serve_with` startup** — previously the second server silently overwrote the first in every map keyed by language; `serve_with` now returns a startup error naming the conflicting `[[lsp_servers]]` entries instead. `ServerConfig::load`/`load_from` (parsing) is unaffected — this check runs only over the applicable configs for a given workspace, so a config with mutually exclusive `heuristics.project_markers` (only one of which is ever applicable in a given workspace) still loads and starts. (#174)
- **`workspace_symbol_search` dispatch order** — changed from `HashMap` iteration order (nondeterministic across runs) to config declaration order via `ToolRouter::resolve_any`'s three-tier resolution (explicit claimer, then catch-all, then first live server). (#174)
- **`Translator::handle_diagnostics` signature** — Breaking change: now takes an additional `notification_cache: &tokio::sync::Mutex<NotificationCache>` parameter, needed for the flycheck-merge fix below. Acceptable pre-1.0. (#244)
- **`DocumentState` API** — Breaking change: `DocumentState` gains a `disk: Option<DiskSync>` field tracking the filesystem snapshot behind the resync mechanism below; existing struct-literal construction must add this field. Acceptable pre-1.0. (#102)
- **`rmcp` 2.2.0** — Breaking change upstream: bump `rmcp` from 1.8.0 to 2.2.0 to align with the MCP 2025-11-25 spec. `rmcp::model::RawResource` and the `Annotated<RawResource>` wrapper were merged into a single flat `rmcp::model::Resource` struct; `McplsServer::list_resources` updated accordingly.
- **`McplsServer::new` / `HandlerContext::new` signatures** — Breaking change: both now take an additional `Arc<Mutex<NotificationCache>>` and an `Arc<[PathBuf]>` workspace-roots snapshot, alongside the existing translator and subscriptions. `Translator::handle_cached_diagnostics` was removed and replaced by `Translator::cached_diagnostics_uri(workspace_roots, file_path) -> Result<String>` and `Translator::diagnostics_from_cache_entry(Option<&DiagnosticInfo>) -> DiagnosticsResult`, so callers control exactly how long the `NotificationCache` lock is held between the two; `Translator::handle_server_logs`/`handle_server_messages` became associated functions taking `&NotificationCache` directly, since neither needed translator state. Acceptable pre-1.0. (#104)
- **`HandlerContext` renamed to `BridgeContext`; `translator` field/parameter no longer `Mutex`-wrapped** — Breaking change: `HandlerContext` is renamed `BridgeContext`, and its `translator` field (plus the corresponding `McplsServer::new` parameter) changed from `Arc<Mutex<Translator>>` to `Arc<Translator>`. `Translator` now manages its own per-field locking internally (see the lock-contention fix below), so the outer mutex is gone; all `Translator::handle_*` methods take `&self` instead of `&mut self`. Acceptable pre-1.0. (#108, #159)
- Bump anyhow from 1.0.102 to 1.0.104
- Bump async-trait from 0.1.89 to 0.1.91
- Bump ignore from 0.4.26 to 0.4.31
- Bump toml from 1.1.2 to 1.1.3
- CI: bump actions/checkout from 6 to 7
- CI: bump EmbarkStudios/cargo-deny-action from 2.0.20 to 2.1.1
- CI: bump cargo-bins/cargo-binstall from 1.20.0 to 1.21.0
- CI: bump softprops/action-gh-release from 3.0.0 to 3.0.2
- CI: bump dorny/paths-filter from 4.0.1 to 4.0.2
- CI: bump lewagon/wait-on-check-action from 1.8.0 to 1.8.1

### Fixed

- **Untrusted project-local config could redirect the spawned LSP command (P1 security)** — `ServerConfig::load()` discovered and loaded `./mcpls.toml` relative to the process's current working directory unconditionally, and that file's `command`/`args` (and `[workspace]`, e.g. `roots`, `heuristics_max_depth`) fed directly into the LSP server mcpls spawns. Running `mcpls` against an untrusted checkout (e.g. `git clone && mcpls`) could execute an attacker-chosen command with no confirmation — not viable to gate interactively since stdio *is* the MCP transport. Breaking change (acceptable pre-1.0): a CWD-discovered `./mcpls.toml` is now ignored by default (a warning names the ignored path); pass `--trust-project-config` or set `MCPLS_TRUST_PROJECT_CONFIG=true` to opt in. An explicit `--config`/`MCPLS_CONFIG` path is unaffected — naming a path is itself consent. Built-in project-marker heuristics (e.g. `Cargo.toml` → rust-analyzer) still apply normally when the project-local file is ignored. Note: the original report's claim that the config's `env` field is attacker-controlled at spawn time does not hold today — `env` is parsed but never passed to the spawned process (no `.envs()` call exists), so this fix is scoped to `command`/`args`/`[workspace]`. (#229)
- **Translator lock contention on concurrent tool calls** — `Translator` no longer sits behind a single `Arc<Mutex<Translator>>` held for the full duration of an LSP round trip. Read-only config (`lsp_clients`, `workspace_roots`, `extension_map`, `expected_languages`) is now `Arc`-shared with independent, short-lived locks, and the document tracker has its own lock acquired only for `ensure_open`. The actual LSP request/response round trip now runs with no lock held at all, so a slow in-flight call (e.g. `get_diagnostics` pulling diagnostics from a busy language server) no longer stalls unrelated calls like `get_hover` behind it for up to 30s. (#108, #159)
- **`document_tracker` lock still spanned disk I/O and the `didOpen`/`didChange` notify in `ensure_open` (P1)** — the lock fixed above was a single lock shared across every language and path, held across `ensure_open`'s own awaits (a `stat`, optionally a full re-read of the file, and the LSP notify — a bounded channel send with no timeout). A wedged language server that stopped draining its stdin could stall `ensure_open` for every other file and language, not just the one talking to that server. `DocumentTracker` now locks its document map only for short, synchronous sections and serializes `ensure_open` per path via a keyed async lock, so calls for different paths never wait on each other; calls for the same path still collapse into exactly one `didOpen`. Breaking change (acceptable pre-1.0): every `DocumentTracker` method now takes `&self` instead of `&mut self`; `get` returns an owned `DocumentState` instead of `Option<&DocumentState>`; `open_paths` returns `Vec<PathBuf>` instead of an iterator; `Translator::document_tracker` is now a plain `Arc<DocumentTracker>` instead of `Arc<Mutex<DocumentTracker>>`, and `Translator::open_document_paths`/`is_document_open` are no longer `async`. (#227)
- **Stale document tracker on external file changes** — `DocumentTracker::ensure_open` now stats the file on every call and resyncs the LSP server via a single full-replacement `textDocument/didChange` when the on-disk content changed. Previously a file was only ever read once per session, so external edits (git checkout/stash, formatters, the MCP host's own Edit/Write tools) went unnoticed by mcpls and produced stale hover/diagnostics/completion results until the process restarted. (#102)
- **CodeQL fork PR checkout** — `actions/checkout@v7` refuses to check out a fork PR's head SHA in `pull_request_target` workflows unless explicitly opted in; set `allow-unsafe-pr-checkout: true` on the CodeQL workflow's checkout step, which was failing every fork-originated PR since the checkout v6 → v7 bump. Safe here because the job carries no secrets and permissions are scoped to `security-events: write` + `contents: read` only.
- **Notification loss and cached-read stalls under translator-lock contention** — `NotificationCache` is now held behind its own `Arc<Mutex<NotificationCache>>`, independent of `Arc<Mutex<Translator>>`, and workspace-root path validation for cache-only reads uses a lock-free `Arc<[PathBuf]>` snapshot instead of locking the translator. Previously, `diagnostics_pump` wrote into the cache through the translator lock: while that lock was held elsewhere for the duration of a slow `textDocument/diagnostic` round-trip, incoming `publishDiagnostics`/log/message notifications were silently dropped (the LSP transport forwards them via a non-blocking `try_send`), and `get_cached_diagnostics`/`read_resource`/`subscribe` — which only ever needed a cached read or a path check — queued behind that same round-trip for as long as it took to complete. (#104)
- **`get_cached_diagnostics` still held the cache lock across `canonicalize()` and result mapping** — the `Translator::handle_cached_diagnostics` split above narrowed but didn't fully close the same lock-contention class: path validation (a filesystem `canonicalize()` syscall) and the cached-diagnostics-to-MCP-shape mapping still ran while holding the `notification_cache` mutex that `diagnostics_pump` also needs. Split into `Translator::cached_diagnostics_uri` (path validation, no lock involved) and `Translator::diagnostics_from_cache_entry` (pure mapping over an already-cloned entry, no lock involved); `get_cached_diagnostics` now holds the cache lock only for the `get_diagnostics(&uri).cloned()` lookup itself. (#104)
- **`read_resource` used the raw, non-canonicalized path to build its diagnostics-cache URI** — `validate_path_against_roots` returns the canonicalized path but the result was discarded, so `read_resource` looked up the cache under the client's original (possibly symlinked or `..`-containing) path instead of the canonical form `diagnostics_pump` actually stores diagnostics under, causing spurious cache misses for otherwise-valid, tracked files. Fixed to build the URI from the validated/canonical path, matching `get_cached_diagnostics`. (#104)
- **`get_diagnostics` silently omitted flycheck/clippy-sourced diagnostics, and lost cached diagnostics entirely on a pull failure** — `Translator::handle_diagnostics` relied exclusively on the LSP pull model (`textDocument/diagnostic`); diagnostics sourced from rust-analyzer's background flycheck process (`cargo check`/clippy — e.g. `unused_imports`, `dead_code`, clippy lints), and empirically some native diagnostics too, are delivered solely via `textDocument/publishDiagnostics` push notifications and were already cached by `NotificationCache`, but `get_diagnostics` never consulted it, unlike `get_cached_diagnostics`. `handle_diagnostics` now takes the shared `NotificationCache` and merges its entry for the file into the pull result (new `Translator::merge_diagnostics`); if the pull request itself errors (e.g. a push-only server, or a timeout), a non-empty cache entry is now returned instead of the error. Deduplication requires matching `(severity, code)` *and* range proximity (overlapping ranges, or start positions within a few lines of each other) rather than full field equality: verified empirically against a live rust-analyzer, the pull and push representations of the same logical diagnostic can carry different `range` and rendered `message`, so exact-equality dedup would have reported it twice — while a code-only key would have silently merged two distinct, unrelated diagnostics that happen to share an error code (e.g. two separate `E0308` mismatches at different call sites). The cache is treated as eventually consistent, same as `get_cached_diagnostics`. (#244)
- **`subscribe()` missed diagnostics already cached before the subscription, and could silently stop pushing updates for non-canonical URIs** — a client subscribing to an `lsp-diagnostics://` URI after the LSP server had already pushed its first `publishDiagnostics` for that file saw nothing until the next push; `subscribe()` now checks the notification cache and immediately replays a `resources/updated` notification when diagnostics are already cached for the URI (the subscription is recorded before the cache check, so at worst a harmless duplicate notification occurs, never a dropped one). Separately, `subscribe`/`unsubscribe` tracked the client's raw request URI while `diagnostics_pump` matches against the canonical LSP path, so a client subscribing with a non-canonical but valid URI (symlink, macOS `/var` vs `/private/var`) received the initial replay but silently stopped receiving further pushes; both now key off the canonicalized path from `validate_path_against_roots`, with `unsubscribe` falling back to the raw URI if the file no longer exists. (#131)
- **`path_to_uri` produced invalid `file://` URIs for paths containing RFC 3986 reserved characters** — filesystem paths containing `[`, `]`, `^`, or `|` (e.g. Next.js dynamic route files like `[...slug].ts`) were embedded in LSP `file://` URIs unencoded; these characters are now percent-encoded (`%5B`, `%5D`, `%5E`, `%7C`), and `uri_to_path` decodes them back to the original path on the return trip. (#151)
- **RUSTSEC-2026-0204** — bump transitive `crossbeam-epoch` dependency (pulled in via `ignore`) from 0.9.18 to 0.9.20 to resolve an invalid pointer dereference in `fmt::Pointer` impls for `Atomic`/`Shared`
- **TSX/JSX diagnostics** — Preserve `typescriptreact`/`javascriptreact` language IDs when deriving mappings from TypeScript/JavaScript server `file_patterns`, fixing JSX parse errors when one server handles both plain and React extensions. (#148)
- **Workspace root URIs** — Build `initialize` workspace folder URIs with the shared `bridge::path_to_uri` encoder instead of splicing raw paths, so a root containing `#` no longer truncates to its parent directory and roots containing `[`/`]` no longer fail initialization. (#221)

## [0.3.7] - 2026-06-23

### Added

- **Streamable HTTP transport** — opt-in `transport-http` Cargo feature enables MCP 2025-11-25 Streamable HTTP transport; pass `--listen <addr>` (or set `MCPLS_LISTEN`) to bind a TCP port instead of using stdio; `--http-path` (default `/mcp`) controls the URL prefix (#122)

- **MCP resources** — expose LSP diagnostics as subscribable MCP resources under the `lsp-diagnostics:///` URI scheme; clients can call `list_resources`, `read_resource`, `subscribe`, and `unsubscribe` (#115)
- **Diagnostics push notifications** — background `diagnostics_pump` tasks relay `textDocument/publishDiagnostics` LSP notifications to subscribed MCP clients via `notifications/resources/updated`
- **RFC-3986 URI codec** — `bridge::resources` module with percent-encoding via `url::Url::from_file_path`; empty-authority injection is rejected to prevent UNC-path attacks on Windows
- **Subscription cap** — `ResourceSubscriptions` enforces a `MAX_SUBSCRIPTIONS = 1_000` limit per session to guard against memory exhaustion
- **MCP tools** — `get_signature_help` (`textDocument/signatureHelp`), `go_to_implementation` (`textDocument/implementation`), `go_to_type_definition` (`textDocument/typeDefinition`), and `get_inlay_hints` (`textDocument/inlayHint`) tools exposing LSP 3.6/3.15/3.17 capabilities (#116)
- **Non-blocking startup for slow LSP servers** — `serve_with` spawns LSP initialization in a background task and starts the MCP server immediately, so the MCP `initialize` handshake no longer waits for the language server to finish loading. Large solutions that take a long time to load (e.g. OmniSharp on a ~130-project Unity solution, ~86 s) no longer trip the MCP client's initialize timeout. (#172)
- **`ServerInitializing` error** — a request for a configured language whose server is still loading returns a dedicated "still initializing, wait and retry" error instead of the misleading "no LSP server configured for language". (#172)

### Changed

- **LSP API** — Breaking change: `InboundMessage` is now non-exhaustive and includes a server-request variant for LSP server-to-client JSON-RPC requests. Downstream exhaustive matches must include a wildcard arm.
- **Error API** — Breaking change: `Error` is now `#[non_exhaustive]` and gains a `ServerInitializing(String)` variant. Downstream exhaustive matches must include a wildcard arm. (#172)

### Fixed

- **Initialize handshake timeout** — the LSP `initialize` request now honors the per-server `timeout_seconds` configuration instead of a hardcoded 30 s, so servers that need longer to load on large projects are no longer killed mid-initialization. (#172)
- **Startup `null` messages** — the LSP receive loop skips bare `null`/non-object JSON-RPC messages (emitted by OmniSharp during startup) and keeps reading, instead of treating them as a fatal protocol error that drops the connection. (#172)
- **Partial-success expected languages** — the "expected languages" set is cleared once background initialization completes, so a language whose server failed to spawn (when others succeeded) falls back to `NoServerForLanguage` instead of reporting `ServerInitializing` forever. (#172)

- **ServerCancelled retry** — `LspClient::request()` now retries up to 3 times with exponential backoff (500 ms → 1 s → 2 s) when an LSP server returns error code -32802 with `data.retriggerRequest: true`, instead of propagating the error immediately to the MCP caller (#128)
- **Integration test readiness gate** — Replaced `publishDiagnostics`-based readiness signal with hover-probe polling (3 consecutive successful hover responses required), matching the ra_e2e approach; fixes 3 of 5 integration tests that failed consistently in isolation after PR #123 (#127)
- **LSP server requests** — Handle server-to-client requests such as `client/registerCapability`, fixing tsgo timeouts.
- **Pull diagnostics** — Omit absent `identifier` and `previousResultId` fields from `textDocument/diagnostic` requests, fixing tsgo `InvalidParams` errors.
- **Integration tests** — Add `[workspace]` table to `tests/fixtures/rust_workspace/Cargo.toml` so cargo treats the fixture as a standalone workspace; fixes 8 rust-analyzer integration tests that failed with "Failed to load workspaces." (#118)
- **e2e coverage** — Add ra_e2e sub-cases for `get_signature_help`, `go_to_implementation`, `go_to_type_definition`, `get_inlay_hints` (4 LSP 3.17 tools from #124 had no coverage); add `list_resources`, `read_resource`, `subscribe_resource`, `unsubscribe_resource` to `McpClient` and ra_e2e_suite (MCP resources path was entirely untested) (#129, #130)

## [0.3.6] - 2026-04-21

### Changed

- Bump rmcp from 1.1.1 to 1.5.0; remove now-redundant `tool_router` struct field (auto-generated by the `#[tool_router]` macro since 1.4.0)
- Bump MSRV from 1.85 to 1.88 (`rmcp-macros 1.5.0` pulls `darling 0.23.0` which requires rustc 1.88)
- Bump tokio from 1.50.0 to 1.52.0
- Bump toml from 1.0.6 to 1.1.2
- Bump clap from 4.5.60 to 4.6.0
- Bump tracing-subscriber from 0.3.22 to 0.3.23
- CI: pin all GitHub Actions to full commit SHAs for supply-chain security
- CI: bump actions/checkout v4 → v6
- CI: bump github/codeql-action v3 → v4
- CI: bump codecov/codecov-action v5 → v6
- CI: bump softprops/action-gh-release 2.6.1 → 3.0.0
- CI: bump EmbarkStudios/cargo-deny-action 2.0.15 → 2.0.17
- CI: bump lewagon/wait-on-check-action 1.5.0 → 1.7.0

### Fixed

- **C/C++ file pattern language detection** — `lsp_servers[].file_patterns` now derives extension-to-language mappings (e.g. `**/*.c` → `c`, `**/*.h` → `c`) and overlays them onto the workspace extension map, so configured language IDs take precedence over built-in defaults
- CI: nightly rustfmt failures when the `rustfmt` component is temporarily unavailable for the latest nightly — now uses `rustup toolchain install nightly --component rustfmt --allow-downgrade`
- CI: CodeQL workflow now runs for fork pull requests (`pull_request_target`)
- CI: labeler workflow uses `pull_request_target` to access labels on fork PRs

## [0.3.5] - 2026-03-17

### Changed

- Version bump to 0.3.5

## [0.3.4] - 2026-02-22

### Changed

- Version bump to 0.3.4

## [0.3.3] - 2026-02-04

### Added

- **Recursive heuristics scanning** (fixes #48) — LSP server heuristics now recursively scan workspace subdirectories for project markers, enabling detection of nested projects (e.g., Python bindings in `python/` subfolder of a Cargo project). Features:
  - `is_applicable_recursive()` method using `ignore` crate for efficient traversal
  - Hardcoded exclusion list: `node_modules`, `target`, `.git`, `__pycache__`, `.venv`, `venv`, `.tox`, `.mypy_cache`, `.pytest_cache`, `build`, `dist`, `.cargo`, `.rustup`, `vendor`, `coverage`, `.next`, `.nuxt`
  - Configurable `heuristics_max_depth` (default: 10) in `[workspace]` section
  - Early termination on first marker match for performance
  - Respects `.gitignore` patterns automatically

### Changed

- **Default configuration** — Include all 6 predefined LSP servers in `ServerConfig::default()` instead of just rust-analyzer. Servers included: rust-analyzer, pyright, typescript, gopls, clangd, zls. Heuristics ensure servers only spawn when project markers exist.
- **BREAKING: `LspServerConfig::should_spawn` signature** — Method now accepts `max_depth: Option<usize>` parameter for recursive search depth control.

## [0.3.2] - 2026-02-03

### Added

**Server-Specific Heuristics** (fixes #37):
- Add `ServerHeuristics` struct with `project_markers` field for spawn filtering
- Prevent spawning LSP servers in projects where they are not applicable
- OR logic: server spawns if ANY marker file exists in workspace
- Default heuristics for common LSP servers:
  - rust-analyzer: `Cargo.toml`, `rust-toolchain.toml`
  - pyright: `pyproject.toml`, `setup.py`, `requirements.txt`, `pyrightconfig.json`
  - typescript-language-server: `package.json`, `tsconfig.json`, `jsconfig.json`
  - gopls: `go.mod`, `go.sum`
  - clangd: `CMakeLists.txt`, `compile_commands.json`, `Makefile`, `.clangd`
  - zls: `build.zig`, `build.zig.zon`
- User-configurable heuristics via `[lsp_servers.heuristics]` in `mcpls.toml`
- Servers without heuristics always attempt spawn (backward compatible)
- Skipped servers logged at INFO level for debugging
- 12 new unit tests for heuristics logic (329 total tests)

## [0.3.1] - 2026-01-24

### Added

**Custom Language Extension Mapping** (3-phase implementation, fixes #33):
- Configurable custom file extension-to-language ID mappings in `mcpls.toml`
- Auto-config creation on first run with 30 sensible default language mappings (Rust, Python, TypeScript, Go, C/C++, Java, and 24 others)
- Extension map automatically built from configuration and integrated through server initialization pipeline
- Graceful fallback to `plaintext` language for unknown file extensions
- Builder pattern for Translator initialization: `Translator::new().with_extensions(HashMap)`
- Comprehensive test coverage with 4 new integration tests (317 total tests)
- Platform-specific config paths: Linux `~/.config/mcpls/`, macOS `~/Library/Application Support/mcpls/`, Windows `%APPDATA%\mcpls\`
- Default language extensions table in configuration documentation showing all 30 built-in mappings

**Graceful LSP Server Degradation** (5-phase implementation, fixes #32):
- System now continues operating even when some LSP servers fail to initialize
- Non-Rust developers can use mcpls without rust-analyzer installed
- Structured error handling with new error types:
  - `ServerSpawnFailure` struct for individual server failure details (language, command, error message)
  - `PartialServerInit` variant for partial success scenarios
  - `AllServersFailedToInit` variant for complete failure
  - `NoServersAvailable` variant for when no servers can be initialized
- `ServerInitResult` type for batch initialization result tracking:
  - Tracks successful servers (HashMap) and failures (Vec) separately
  - Helper methods: `has_servers()`, `all_failed()`, `partial_success()`
  - Inspection methods: `server_count()`, `failure_count()`
- `spawn_batch()` method for initializing multiple LSP servers:
  - Sequential spawning with graceful degradation
  - Never panics or returns early on individual failures
  - Comprehensive logging (info for successes, error for failures)
  - Returns complete failure information for user feedback
- Refactored `serve()` function with three graceful degradation outcomes:
  - All servers succeeded: serve normally
  - Partial success: log warnings and continue with available servers
  - All servers failed: return `AllServersFailedToInit` error
  - No servers available: return `NoServersAvailable` error with clear message

**Testing**:
- 38 new tests covering all graceful degradation scenarios + 4 new tests for extension mapping (317 total tests, up from 275)
- Tests for empty configs, single failures, multiple failures, edge cases, and extension mapping scenarios
- Tests for logging behavior and error message formatting
- Integration tests for complete serve() function degradation and extension map initialization

**Documentation Updates**:
- Configuration documentation with extension mapping table and 30 built-in language mappings
- Updated README with custom extension configuration examples
- Added language_extensions section to TOML configuration reference

### Changed

- **Language detection API** — Breaking change: `detect_language()` now requires explicit `HashMap<String, String>` parameter instead of `Option`. This enables proper extension mapping support.
- **Error message clarity** — SEC-01: Removed redundant "No LSP servers available" prefix from error messages to reduce information disclosure
- **Shorter tool descriptions** — Condensed MCP tool descriptions for better compatibility with AI agent context windows
- **LSP server initialization** — Switched from fail-fast to graceful degradation strategy
- **Error handling** — More descriptive error messages showing which servers failed and why
- **Logging** — Added warning-level logs for partial success scenarios
- **Documentation** — Updated lib.rs crate documentation with graceful degradation and extension mapping overview

### Fixed

- **Documentation link** — Disambiguated `error` module link in crate docs (was causing `rustdoc::broken-intra-doc-links` warning)
- **Test isolation** — Fixed test isolation issue in `test_load_does_not_overwrite_existing_config` by properly saving and restoring working directory, resolving llvm-cov coverage job failures

## [0.3.0] - 2025-12-28

Major feature release adding LSP notification handling and 3 new MCP tools for real-time diagnostics and server monitoring.

### Added

**New MCP Tools (3 tools)**:
- `get_cached_diagnostics` — Fast access to push-based diagnostics from LSP server notifications. Returns cached diagnostics without triggering new analysis, ideal for quick error checks.
- `get_server_logs` — Debug LSP issues with internal log messages (`window/logMessage`). Supports level filtering (error, warning, info, debug) and configurable limits.
- `get_server_messages` — User-facing messages from the language server (`window/showMessage`). Captures prompts, warnings, and status updates that would normally appear in IDE popups.

**LSP Notification Handling**:
- New `NotificationCache` for storing LSP server notifications (diagnostics, logs, messages)
- Bounded channel-based storage with configurable limits (1000 diagnostics, 500 logs, 100 messages)
- Cross-platform file URI handling with `url::Url` for Windows compatibility
- Support for `textDocument/publishDiagnostics`, `window/logMessage`, and `window/showMessage` notifications

**Enhanced Tool Descriptions**:
- All 16 MCP tools now have detailed `#[tool(description)]` explaining purpose, return values, and use cases
- All parameter structs have `#[schemars(description)]` for JSON schema documentation
- Helps AI agents understand when and how to use each tool

**Testing**:
- 28 new tests for notification handling (157 total tests, up from 129)
- Tests for diagnostic caching with multiple severities, codes, and data
- Tests for log filtering by level
- Tests for message type handling
- Cross-platform URI tests

### Changed

- **MCP Tools reorganized** — README now groups 16 tools into categories: Code Intelligence, Diagnostics & Analysis, Refactoring, Call Hierarchy, Server Monitoring
- **mcpls-core** — `url` crate moved from dev-dependencies to dependencies for cross-platform URI handling
- **Documentation** — Updated tools-reference.md with all 16 tools (was 8)

### Fixed

- **Windows file URI format** — Fixed cached diagnostics lookup on Windows. Was using `format!("file://{}", path)` which produces incorrect URIs on Windows (`file://C:/...` instead of `file:///C:/...`). Now uses `Url::from_file_path()` for cross-platform compatibility.

### Removed

- **Dead code cleanup** — Removed ~1100 lines of unused `ToolHandler` trait implementations from `handlers.rs`
- **ADR documents** — Moved Architecture Decision Records to internal `.local/` folder (not distributed)

## [0.2.2] - 2025-12-27

Patch release with critical bug fixes for LSP server process management.

### Fixed

- **LSP child process lifetime** — Fixed critical bug where the LSP server process (rust-analyzer) was killed immediately after initialization. The `tokio::process::Child` handle was not being stored, causing `kill_on_drop` to terminate the process. Now the server process stays alive for the lifetime of the MCP session.

- **Absolute workspace path** — Fixed workspace path resolution to use absolute paths with canonicalization. Previously, when no workspace roots were configured, a relative path `"."` was used which resulted in invalid `file://.` URI that rust-analyzer couldn't handle.

### Added

- **Codecov badge** — Added code coverage badge to README with Codecov integration.

### Changed

- **CI workflow** — Fixed codecov upload by adding token for protected branches.
- **Test runner** — Switched from `cargo test` to `cargo nextest run` in CI and documentation for faster test execution.

## [0.2.1] - 2025-12-27

Patch release with bug fix and documentation improvements.

### Fixed

- **Infinite loop on EOF** — Fixed infinite warning loop when LSP server terminates or stdin reaches EOF. Now returns `ServerTerminated` error cleanly instead of flooding logs with "Malformed header" warnings.

### Added

- **Prerequisites section in README** — Added rust-analyzer installation instructions with multiple methods (rustup, Homebrew, package managers). Includes important note about "LSP server process terminated unexpectedly" error when language server is missing.

## [0.2.0] - 2025-12-27

Enhanced LSP features release with 5 new MCP tools for advanced code intelligence.

### Added

**New MCP Tools (5 tools)**:
- `workspace_symbol_search` — Search for symbols by name across the entire workspace with optional kind filtering and result limits
- `get_code_actions` — Get available code actions (quick fixes, refactorings) at a position or range, with kind filtering support
- `prepare_call_hierarchy` — Prepare call hierarchy at a cursor position, returning callable items for further exploration
- `get_incoming_calls` — Find all callers of a function (who calls this?) with location information
- `get_outgoing_calls` — Find all callees of a function (what does this call?) with call site ranges

**Testing & Quality**:
- 33 new unit tests for enhanced features (105 total tests, up from 72)
- Comprehensive validation tests for position bounds and input parameters
- Handler tests for all new MCP tools
- Cross-platform file URI handling for Windows compatibility

**Security Enhancements**:
- URI scheme validation for call hierarchy (enforces `file://` scheme)
- Path validation in all call hierarchy handlers
- JSON size limits for call hierarchy item deserialization
- Position upper bound validation (max 1,000,000 for line/character)

### Changed

- Updated test count from 72 to 105 tests
- MCP tool handlers now use compact JSON serialization for better performance
- Enhanced position validation with upper bounds across all position-based tools

### Fixed

- Cross-platform file URI handling now works correctly on Windows
- URL crate added for proper file URI creation in tests

## [0.1.0] - 2025-12-25

Initial release of mcpls - Universal MCP to LSP bridge enabling AI agents to access semantic code intelligence.

### Added

**Core Features**:
- Universal MCP to LSP bridge exposing semantic code intelligence to AI agents
- 8 MCP tools for code intelligence:
  - `get_hover` - Type information and documentation at cursor position
  - `get_definition` - Symbol definition location (go-to-definition)
  - `get_references` - Find all references to a symbol across workspace
  - `get_diagnostics` - Compiler errors, warnings, and hints
  - `rename_symbol` - Workspace-wide symbol renaming with preview
  - `get_completions` - Code completion suggestions with documentation
  - `get_document_symbols` - List all symbols in a document (outline view)
  - `format_document` - Code formatting according to language server rules
- LSP client implementation with JSON-RPC 2.0 transport over stdio
- Support for multiple concurrent language servers (one per language)
- Intelligent LSP server lifecycle management (spawn, initialize, shutdown)
- Position encoding conversion (MCP 1-based to LSP 0-based, UTF-8/UTF-16/UTF-32)
- Document state tracking with lazy loading and synchronization
- Path validation and workspace boundary security
- TOML configuration support with multiple discovery locations

**Language Support**:
- Built-in rust-analyzer support (zero-config for Rust projects)
- Configurable support for any LSP-compliant language server:
  - Python (pyright, pylsp)
  - TypeScript/JavaScript (typescript-language-server)
  - Go (gopls)
  - C/C++ (clangd)
  - Java (jdtls)
  - And any other LSP 3.17 compliant server

**CLI & Configuration**:
- `mcpls` binary with stdio transport for MCP protocol
- Configuration file support (`mcpls.toml`) with auto-discovery:
  - `--config` flag
  - `$MCPLS_CONFIG` environment variable
  - `./mcpls.toml` (current directory)
  - `~/.config/mcpls/mcpls.toml` (user config)
- Structured logging (JSON and human-readable formats)
- Log level control via `--log-level` and `$MCPLS_LOG`
- Environment variable support for all settings
- Workspace root auto-detection from current directory

**Testing Infrastructure**:
- 72+ unit and integration tests (100% pass rate)
- Mock LSP server for isolated unit testing
- Integration tests with real rust-analyzer
- End-to-end MCP protocol tests
- Test fixtures (Rust workspace, configuration files)
- cargo-nextest configuration for parallel test execution
- 51.32% code coverage baseline

**Documentation**:
- Comprehensive README with quick start guide
- User documentation:
  - Getting started guide with Claude Code integration
  - Configuration reference with examples
  - Tools reference (all 8 MCP tools documented)
  - Troubleshooting guide with common issues
- API documentation (rustdoc) for all public APIs
- Architecture Decision Records (7 ADRs):
  - ADR-001: Workspace structure
  - ADR-002: Error handling strategy
  - ADR-003: Async runtime selection
  - ADR-004: Position encoding conversion
  - ADR-005: Document state management
  - ADR-006: Configuration format
  - ADR-007: rmcp integration
- Example configurations for multiple languages

**Quality & CI/CD**:
- Comprehensive CI/CD pipeline with GitHub Actions
- Multi-platform testing (Linux, macOS, Windows)
- Security audit with cargo-deny (advisories, licenses, bans)
- Clippy linting (pedantic + nursery level warnings)
- rustfmt code formatting enforcement
- Documentation completeness checks
- Code coverage reporting with codecov
- MSRV enforcement (Rust 1.85, Edition 2024)
- Automated release workflow:
  - Binary builds for 5 platforms (Linux x86_64, Linux musl, macOS x86_64, macOS aarch64, Windows x86_64)
  - Automatic publishing to crates.io (mcpls-core first, then mcpls)
  - GitHub Releases with binary artifacts
  - Changelog integration

**Performance & Optimization**:
- Optimized release profile with LTO and code generation settings
- Binary size optimization (strip symbols, single codegen unit)
- Async-first design for concurrent LSP server management
- Efficient document synchronization (incremental updates)
- Lazy initialization of LSP servers
- Resource limits and timeouts

**Security**:
- Path validation for all file operations (workspace boundary checks)
- No `unsafe` code allowed (enforced by lints)
- Regular dependency audits (cargo-deny)
- License compliance verification (MIT OR Apache-2.0)
- Secure LSP server process spawning
- Input validation for all MCP tool parameters

**Developer Experience**:
- Workspace-based Cargo project (mcpls-core library, mcpls CLI)
- Comprehensive error messages with context
- Tracing-based logging with structured output
- Mock infrastructure for testing
- Clear contribution guidelines
- Issue and PR templates

### Changed

- N/A (initial release)

### Deprecated

- N/A (initial release)

### Removed

- N/A (initial release)

### Fixed

- N/A (initial release)

### Security

- Path validation prevents access outside workspace boundaries
- All LSP file operations validated against workspace roots
- Resource limits enforced for document tracking
- No unsafe code (enforced via workspace lints)
- Regular security audits via cargo-deny in CI
- Dependency vulnerability scanning on every commit

## Technical Details

**Architecture**:
```mermaid
flowchart TB
    A["AI Agent (Claude)"] <-->|"MCP Protocol"| B["mcpls Server (rmcp)"]
    B --> C["Translation Layer"]
    C --> D["LSP Client Manager"]
    D <-->|"LSP Protocol"| E["Language Servers"]
```

**Dependencies**:
- rmcp 0.12 - Official MCP Rust SDK
- lsp-types 0.97 - LSP type definitions
- tokio 1.48 - Async runtime
- serde/serde_json 1.0 - Serialization
- clap 4.5 - CLI argument parsing
- tracing 0.1 - Structured logging

**Supported Platforms**:
- Linux x86_64 (glibc and musl)
- macOS x86_64 (Intel)
- macOS aarch64 (Apple Silicon)
- Windows x86_64

**Rust Version**:
- MSRV: 1.85
- Edition: 2024
- Stable Rust required

**Installation Methods**:
1. From crates.io: `cargo install mcpls`
2. From source: `cargo install --path crates/mcpls-cli`
3. Pre-built binaries from GitHub Releases

**Configuration Example**:
```toml
[[lsp_servers]]
language_id = "rust"
command = "rust-analyzer"
args = []
file_patterns = ["**/*.rs"]

[[lsp_servers]]
language_id = "python"
command = "pyright-langserver"
args = ["--stdio"]
file_patterns = ["**/*.py"]
```

**Usage with Claude Code**:
Add to `~/.claude/mcp.json`:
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

## Known Limitations

- LSP servers must be installed separately (not bundled)
- Language server initialization can take 1-5 seconds on first use
- Limited to LSP 3.17 protocol features
- No support for LSP extensions (server-specific features)
- Document synchronization is full-text (not incremental at protocol level)

## Future Roadmap

**Phase 7** (Enhanced Features) — ✅ **Completed in v0.2.0**:
- ✅ Workspace symbol search across files
- ✅ Code actions (quick fixes, refactorings)
- ✅ Call hierarchy (incoming/outgoing calls)
- Semantic tokens (syntax highlighting) — planned
- Type hierarchy — planned
- Inlay hints — planned

**Phase 8** (Performance & Scale):
- LSP server connection pooling
- Response caching
- Incremental document sync at protocol level
- Batch request optimization
- Memory usage optimization

**Phase 9** (Developer Experience):
- Configuration schema with validation
- Better error messages with recovery suggestions
- Progress reporting for long operations
- Workspace auto-discovery
- LSP server auto-detection and installation

[Unreleased]: https://github.com/bug-ops/mcpls/compare/v0.11.0...HEAD
[0.11.0]: https://github.com/bug-ops/mcpls/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/bug-ops/mcpls/compare/v0.9.1...v0.10.0
[0.9.1]: https://github.com/bug-ops/mcpls/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/bug-ops/mcpls/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/bug-ops/mcpls/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/bug-ops/mcpls/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/bug-ops/mcpls/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/bug-ops/mcpls/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/bug-ops/mcpls/compare/v0.3.9...v0.4.0
[0.3.9]: https://github.com/bug-ops/mcpls/compare/v0.3.8...v0.3.9
[0.3.8]: https://github.com/bug-ops/mcpls/compare/v0.3.7...v0.3.8
[0.3.7]: https://github.com/bug-ops/mcpls/compare/v0.3.6...v0.3.7
[0.3.6]: https://github.com/bug-ops/mcpls/compare/v0.3.5...v0.3.6
[0.3.5]: https://github.com/bug-ops/mcpls/compare/v0.3.4...v0.3.5
[0.3.4]: https://github.com/bug-ops/mcpls/compare/v0.3.3...v0.3.4
[0.3.3]: https://github.com/bug-ops/mcpls/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/bug-ops/mcpls/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/bug-ops/mcpls/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/bug-ops/mcpls/compare/v0.2.2...v0.3.0
[0.2.2]: https://github.com/bug-ops/mcpls/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/bug-ops/mcpls/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/bug-ops/mcpls/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/bug-ops/mcpls/releases/tag/v0.1.0
