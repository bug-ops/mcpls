---
aliases:
  - Position encoding layer
  - MCP/LSP position conversion
tags:
  - sdd
  - spec
  - bridge
  - encoding
created: 2026-08-05
status: implemented
related:
  - "[[constitution]]"
  - "[[lsp/001-lsp-server-lifecycle-and-respawn/spec]]"
  - "[[config/001-config-discovery-and-heuristics/spec]]"
---

# Feature: Position Encoding Conversion Between MCP and LSP

> [!info] Metadata
> **Author**: retroactive spec, authored during the `.local/specs/` → `specs/` migration and gap
> analysis (no single originating commit/PR — this documents already-shipped, working
> functionality accreted across multiple PRs)
> **Type**: core subsystem (critical path)
> **Priority**: P1 (retroactive — reflects the criticality of a subsystem every tool call depends
> on, not an open defect)

> [!success] Resolution
> This is a retroactive spec: `crates/mcpls-core/src/bridge/encoding.rs` already implements
> everything described below. There is no single originating PR to cite — the module has been
> extended incrementally (negotiated-encoding support via PR #289/#291 referenced from
> [[lsp/004-lsp-318-draft-gaps/spec|spec lsp/004]]'s Resolution callout, char-boundary panic fixes, astral
> character / surrogate-pair edge cases) rather than designed once. Representative evidence: the
> module's 20+ unit tests (`crates/mcpls-core/src/bridge/encoding.rs`, `mod tests`) cover UTF-8,
> UTF-16, and UTF-32 round trips, ASCII-identical-across-encodings, out-of-bounds fallback,
> mid-character-boundary rejection, astral (non-BMP) characters, and CRLF line-ending handling.

## 1. Overview

### Problem Statement

MCP and LSP disagree on two axes for every position mcpls translates between a client and a
language server:

1. **Line/column base**: MCP positions are 1-based (line 1, character 1 is the start of a file);
   LSP positions are 0-based.
2. **Character unit**: LSP's `PositionEncodingKind` allows a server to negotiate UTF-8, UTF-16, or
   UTF-32 code units for its `character` field (`initialize`'s
   `capabilities.general.positionEncodings`, negotiated in
   [[lsp/001-lsp-server-lifecycle-and-respawn/spec|spec lsp/001]]'s `LspServer::spawn`). MCP's own
   character columns are always UTF-16 code units (the pre-negotiation, universally-supported
   default). A server that negotiates UTF-8 or UTF-32 requires re-deriving the column from the
   line's actual text, not a fixed arithmetic offset — a naive 1:1 column mapping silently
   corrupts every position on a line containing any multi-byte character (accented letters,
   CJK text, emoji, or any astral-plane code point).

Getting this wrong is not a cosmetic bug: every navigation tool (hover, definition, references,
rename, call hierarchy, diagnostics ranges) depends on exact position round-tripping. A one-column
drift on a line with a preceding multi-byte character silently points at the wrong symbol, with no
error raised — the request "succeeds" against the wrong location.

### Goal

Every MCP↔LSP position conversion (a) correctly maps MCP's 1-based/UTF-16 convention to and from
LSP's 0-based/negotiated-encoding convention, for `Utf8`/`Utf16`/`Utf32`; (b) never panics on
untrusted input (a server-reported byte offset that lands mid-character); and (c) degrades to a
safe fallback (the raw, unconverted value) rather than silently producing a plausible-looking but
wrong position when an exact conversion is not possible.

### Out of Scope

- Negotiating which encoding a server uses — that is `LspServer::spawn`'s responsibility
  ([[lsp/001-lsp-server-lifecycle-and-respawn/spec|spec lsp/001]]); this spec covers only the conversion
  math once an encoding is known.
- Line-ending normalization — `line_text` is always sourced without its terminator (via
  `str::lines()` or equivalent), so CRLF vs. LF is not this module's concern.
- Range conversion orchestration (which end of a range needs which line's text) — that lives in
  `bridge/translator/encoding_ctx.rs`, a consumer of this module, not part of it.

## 2. User Stories

### US-001: Hover/definition/rename land on the correct symbol on a non-ASCII line

AS AN AI coding agent operating on a file containing non-ASCII characters (accented letters, CJK
comments, emoji in string literals)
I WANT every position-based tool call to resolve to the exact character the client meant, even
when the negotiated LSP server encoding differs from MCP's UTF-16 convention
SO THAT hover/definition/rename/etc. never silently target the wrong symbol on such a line

**Acceptance criteria:**
```
GIVEN a line of text containing a multi-byte UTF-8 character before the target column
  AND the LSP server has negotiated UTF-8 position encoding
WHEN mcpls converts an MCP (1-based, UTF-16) position to an LSP (0-based, UTF-8) position
THEN the resulting LSP character offset correctly points at the same character the MCP caller
     specified, re-derived from the line's actual text rather than a fixed arithmetic offset
```

### US-002: A malformed or out-of-bounds position never crashes the process

AS A mcpls operator
I WANT a server-reported byte offset that lands mid-character, or a client-reported column past
the end of a line, to be handled gracefully
SO THAT a single malformed position cannot panic a request handler (a panic there sends no
response, so that request would wait out the client's timeout)

**Acceptance criteria:**
```
GIVEN a byte offset that lands inside a multi-byte character (not on a UTF-8 char boundary)
WHEN a column type's at_byte or byte_offset_in is called with that offset
THEN the function returns an Err, never panics

GIVEN an MCP character column past the end of the target line's text
WHEN mcp_to_lsp_position converts it
THEN the column is clamped to the line's length in the target encoding (LSP 3.17) and reported exact
     rather than erroring the whole request
```

## 3. Functional Requirements

| ID | Requirement | Priority |
|----|------------|----------|
| FR-001 | THE SYSTEM SHALL convert an MCP position (1-based line/character) to an LSP position (0-based) via `mcp_to_lsp_position` (taking the typed `Position`), and the inverse via `lsp_to_mcp_position`; both are crate-private and return `Converted<lsp_types::Position>` / `Converted<Position2D>`, pairing the value with a `ColumnFidelity` (`Exact` or `PassedThrough`) | must |
| FR-002 | WHEN the negotiated encoding is `Utf16` THE SYSTEM SHALL perform a pure line/column offset with no `line_text` lookup — byte-for-byte identical to fixed-encoding (pre-negotiation) behavior, since MCP's own columns are already UTF-16 | must |
| FR-003 | WHEN the negotiated encoding is `Utf8` or `Utf32` AND `line_text` is available THE SYSTEM SHALL re-derive the column in the target encoding's units from the line's actual text, not a fixed arithmetic offset | must |
| FR-004 | WHEN `line_text` is unavailable (e.g. the file could not be read) THE SYSTEM SHALL fall back to the raw, unconverted MCP/LSP character, reported as `PassedThrough`, rather than failing the request (except column 0, which is always `Exact`) | must |
| FR-005 | WHEN a re-derived character offset does not round-trip exactly (lands inside a multi-unit character, e.g. a UTF-16 surrogate pair or a multi-byte UTF-8 sequence) THE SYSTEM SHALL fall back to the raw value, reported as `PassedThrough`, rather than silently rounding forward to the next character boundary | must |
| FR-006 | WHEN a byte offset that is not on a UTF-8 character boundary is converted to a column, or `byte_offset_in` is given a UTF-8 column that is not on one, THE SYSTEM SHALL return an `Err(OffsetError)`, never panic | must |
| FR-007 | THE SYSTEM SHALL support parsing (`PositionEncoding::from_lsp`) and serializing (`PositionEncoding::to_lsp`) the three LSP-defined encoding kind strings: `"utf-8"`, `"utf-16"`, `"utf-32"` | must |
| FR-008 | WHEN an MCP position is converted to the 0-based LSP base THE SYSTEM SHALL subtract 1 from a `NonZeroU32` line and character, so an MCP position of `0` is unrepresentable (FR-015) and the subtraction cannot underflow | must |
| FR-009 | WHEN a column is past the end of the line text THE SYSTEM SHALL clamp it to the line length in the target units; the result is `Exact` for an MCP column and `PassedThrough` for a server column (the server's text differs from ours) | must |
| FR-010 | THE SYSTEM SHALL treat column 0, the UTF-16 fast path, and the LSP `u32::MAX` end-of-line sentinel (server to MCP) as `Exact` without consulting `line_text` | must |
| FR-011 | THE SYSTEM SHALL split `line_text` and disk reads into lines per the LSP 3.17 line model (`\n`, `\r\n` and a lone `\r` end a line, the terminator is excluded, the empty line after a final terminator exists); servers that split only on `\n`/`\r\n` disagree on files containing a lone `\r` | must |
| FR-012 | THE SYSTEM SHALL bound a tracked-document line lookup by line checkpoints (`DocumentText`), not a whole-document scan | must |
| FR-013 | THE SYSTEM SHALL cap one response's disk-read I/O for position conversion at 4 times `workspace.max_file_size` (4 times the default when the limit is `0`) and at most 256 MiB, and reject `workspace.max_file_size` above 1 GiB | must |
| FR-014 | THE SYSTEM SHALL reject a client-supplied line or character that is 0 or above 1,000,000 with invalid parameters (`-32602`) for every position- or range-taking tool, before any server is asked. `Position` holds non-zero integers and is built from client input only by `Position::from_client`; a `PositionRange` has `start <= end`, and `format_range` and `get_code_actions` additionally take a `BoundedRange` of at most 10,000 lines | must |
| FR-015 | THE SYSTEM SHALL represent every 1-based MCP position as `NonZeroU32` line and character: `Position2D` (the output and hierarchy-item position) has non-zero fields, so a zero is unrepresentable. Deserializing a `Position2D`, a `Range` or a client-supplied `HierarchyItem` with a zero line or character fails with the serde error, and the generated schema declares `minimum: 1`. `Position2D` is `Ord` (line first, then character) and `Hash` | must |
| FR-016 | THE SYSTEM SHALL keep the three column meanings in distinct types in `bridge/encoding.rs`, the only place that shifts between bases and units: `LspLine` (0-based line), `Utf16Column` (0-based UTF-16 column, the MCP unit) and `ServerColumn` (0-based column in the units of the encoding a server negotiated, carrying that encoding). Converting a column to a byte offset (`byte_offset_in`) and back (`at_byte`) is a method of the column type, so a column cannot be resolved with a mismatched encoding; there is no free-standing converter object and no raw `u32` column helper. `convert_column` stays the one private `u32` core with no other caller; its callers' surface is the typed wrappers `to_server_column` and `to_utf16_column`, which take and return column types | must |
| FR-017 | THE SYSTEM SHALL resolve `byte_offset_in` to the first character boundary at or after the column (`OffsetError::PastEnd` beyond the end of the text, `InsideCharacter` for a UTF-8 column not on a boundary) and `at_byte` to the column of a boundary byte offset (`PastEnd`, `InsideCharacter`, `TooLong`); for any boundary column `at_byte(byte_offset_in(c)) == c` | must |
| FR-018 | THE fields of `Position2D` SHALL be private: it is built by `Position2D::from_mcp(line, character)` and read through `line()` and `character()`, `LspLine` and `Position2D` expose constructors and getters instead of fields, and `DocumentTracker::line_text` takes an `LspLine`, so no translator or the bench tool writes a hand-made 1-based/0-based shift. UTF-16 column scanning of a line, the label substring offsets of a completion or code action label (`LabelOffsets`, which takes `ServerColumn` values that carry their encoding so a unit/encoding mismatch does not compile) and the `OffsetError` type (no `String` errors, no silent truncation of an offset) all live in `bridge/encoding.rs` | must |
| FR-019 | THE SYSTEM SHALL index a line once per response (checkpoints every 1 KiB) and answer every conversion on it from that index, so a response costs time linear in line length plus positions. Lines read from disk are always memoized (their bytes are bounded by FR-013). Lines taken from tracked documents are memoized up to 32 MiB per response; beyond it one overflow slot holds the latest line and each further index build is charged to a 64 MiB budget, past which columns pass through unconverted and `positions_degraded` is set (#994) | must |
| FR-020 | `Utf16Column::at_byte` SHALL NOT be part of the public API (removed, breaking; #994) | must |

## 4. Non-Functional Requirements

| ID | Category | Requirement |
|----|----------|-------------|
| NFR-001 | Safety | No conversion path may panic on untrusted input (a server-reported or client-reported offset), since a panicking handler sends no response and its request would hang until the client's timeout |
| NFR-002 | Correctness | ASCII-only text must convert identically regardless of negotiated encoding (`Utf8`==`Utf16`==`Utf32` for pure-ASCII lines), since ASCII characters are exactly 1 byte/1 UTF-16 unit/1 code point in every encoding |
| NFR-003 | Performance | Conversion for the common case (`Utf16`, the default and most-negotiated encoding per `config/mod.rs`'s `default_position_encodings` doc comment) must be O(1) — no `line_text` scan at all |
| NFR-004 | Testability | Every fallback path (missing `line_text`, out-of-bounds, mid-character-boundary, astral/surrogate-pair) must have a dedicated regression test, since these are exactly the cases a naive implementation gets wrong silently |

## 5. Data Model

| Entity | Description | Key Attributes |
|--------|-------------|-----------------|
| `PositionEncoding` | The three LSP-negotiable character-counting conventions | `Utf8`, `Utf16` (default), `Utf32` |
| `LspLine` | 0-based line, the LSP base; the only conversions to and from the 1-based MCP line are `from_mcp(NonZeroU32)` and `to_mcp() -> NonZeroU32` | `new(u32)`, `get()`, `lines_through(last)`, `saturating_add(u32)` |
| `Utf16Column` | 0-based UTF-16 column, the MCP unit | `new(u32)`, `get()`, `from_mcp(NonZeroU32)`, `to_mcp() -> NonZeroU32`, `byte_offset_in(text) -> Result<usize, OffsetError>`, `at_byte(text, byte) -> Result<Self, OffsetError>` |
| `ServerColumn` | 0-based column in the negotiated encoding's units, bound to that encoding (crate-internal) | `new(units, encoding)`, `byte_offset_in(text)`, `at_byte(text, byte, encoding)` |
| MCP position | 1-based `(line, character)`, character always in UTF-16 units | `line: NonZeroU32`, `character: NonZeroU32` (`Position`, `Position2D`) |
| LSP `Position` (`lsp_types::Position`) | 0-based `(line, character)`, character in the negotiated encoding's units | `line: u32`, `character: u32` |

## 6. Edge Cases and Error Handling

| Scenario | Expected Behavior |
|----------|--------------------|
| Negotiated encoding is `Utf16` | Pure arithmetic offset; `line_text` never consulted even if supplied (locked in by `test_utf16_negotiated_ignores_line_text`) |
| Negotiated encoding is `Utf8`/`Utf32`, ASCII-only line | All three encodings agree (`test_mcp_to_lsp_position_ascii_identical_across_encodings`) |
| Negotiated encoding is `Utf8`, line contains a 2-byte character (e.g. `é`) before the target column | Column re-derived in bytes, one further than a naive UTF-16-based offset (`test_mcp_to_lsp_position_utf8_negotiated_multibyte`) |
| Negotiated encoding is `Utf8`, line contains an astral character (e.g. `𝄞`, 4 UTF-8 bytes / 2 UTF-16 units) | Column correctly re-derived across the surrogate pair (`test_mcp_to_lsp_position_utf8_negotiated_astral_char`) |
| MCP character offset lands mid-surrogate-pair (client miscounted an astral character) | Falls back to the raw offset, flagged `PassedThrough`, rather than rounding forward past the whole character (`test_mcp_to_lsp_position_mid_surrogate_falls_back`) |
| Byte offset lands mid-character (not a char boundary) | `Err`, not a panic (the column-type `at_byte` mid-character tests) — a documented regression fix, since `text[..byte_offset]` would otherwise panic the handler |
| MCP character far past the end of a short line | Clamped to the line length in target units, `Exact` (`test_mcp_to_lsp_position_past_end_of_line_clamps_exactly`) |
| Server character past the end of its line text | Clamped but `PassedThrough` (`test_lsp_to_mcp_position_past_end_of_line_clamps_but_is_flagged_as_stale_text`) |
| `line_text` is `None` (file unreadable) | Falls back to the raw value, `PassedThrough` (`test_mcp_to_lsp_position_missing_line_text_passes_through_flagged`) |
| Column 0, either direction, no `line_text` | `Exact` (`test_column_zero_is_exact_without_line_text_in_both_directions`) |
| Server `character == u32::MAX` | `Exact`, returned unchanged (`test_lsp_to_mcp_position_character_max_is_exact_for_non_utf16`) |
| Negotiated encoding is `Utf16`, any column | Always `Exact` (`test_utf16_is_always_exact`) |
| MCP position `(0, 0)` | Unrepresentable: `Position2D`, `Position` and the hierarchy-item input reject a zero line or character at deserialization (FR-015) |
| CRLF-terminated source line | No column shift — `line_text` never includes the terminator (`test_mcp_to_lsp_position_utf8_negotiated_crlf_line_text`) |
| rust-analyzer itself rejects a position as out-of-range (its own internal `"Invalid offset LineCol { .. }"` error, distinct from this module's own conversion fallbacks) | Sanitized to a clean `"position out of range for this document"` message by `Error::LspServerError`'s `Display` impl (`crates/mcpls-core/src/error.rs`, #399) before reaching the MCP caller — out of this module's scope (it never sees LSP server-reported errors), but worth cross-referencing since both concern "position out of range" |

## 7. Success Criteria

| ID | Metric | Target |
|----|--------|--------|
| SC-001 | `cargo nextest run -E 'package(mcpls-core) and test(encoding)'` | All existing unit tests in `bridge/encoding.rs` pass |
| SC-002 | Round-trip property: `lsp_to_mcp_position(mcp_to_lsp_position(Position { line: l, character: c }, ...), ...) == Position2D::from_mcp(l, c)` for the `Utf16` fast path, with `l` and `c` non-zero | Holds for `line`/`char` in `1..100` (`test_roundtrip`); a zero cannot be constructed |
| SC-003 | No panic on any fuzzed/adversarial byte offset within `0..=text.len()` | Every offset either succeeds or returns `Err`, never panics |
| SC-004 | Column round trip per encoding: `at_byte(byte_offset_in(c)) == c` for every boundary column of strings with astral characters and CRLF, for `Utf16Column` and `ServerColumn` in all three encodings | Holds (property tests in `bridge/encoding/column_acceptance_tests.rs`) |
| SC-005 | Every `Position2D` definition in the golden `tools/list` schema declares `minimum: 1` | Holds (`tests/position_acceptance.rs`) |

## 8. Agent Boundaries

### Always (without asking)
- Add a dedicated unit test for any new fallback/edge case discovered (astral characters,
  surrogate pairs, out-of-bounds, mid-character boundaries follow this pattern already)
- Keep the `Utf16` fast path free of any `line_text` scan — this is a deliberate performance/
  correctness invariant (NFR-003), not an accidental optimization

### Ask First
- Changing the fallback behavior (raw/unconverted value) to instead error the whole request —
  this is a deliberate design choice (graceful degradation over hard failure) that several
  existing tests lock in

### Never
- Slice `text` at a byte offset without first checking `text.is_char_boundary(offset)` — this is
  exactly the panic class the column types' boundary checks exist to prevent, and such a
  panic leaves that request without a response

## 9. Open Questions

None — this is a retroactive spec documenting stable, already-shipped, well-tested behavior.

## 10. See Also

- [[constitution]] — project principles
- [[MOC-specs]] — all specifications
- [[lsp/003-lsp-types-unmaintained-migration/spec|spec lsp/003]] — names `bridge/encoding.rs` as the
  critical-path code most sensitive to any `lsp-types`/`ls-types` type-level divergence
- [[lsp/004-lsp-318-draft-gaps/spec|spec lsp/004]] — Resolution callout documents the PRs (#289/#291)
  that wired negotiated `PositionEncodingKind` into this module and `DocumentTracker`-backed line
  lookups
- [[lsp/001-lsp-server-lifecycle-and-respawn/spec|spec lsp/001]] — where `PositionEncodingKind` is
  negotiated during `LspServer::spawn`'s `initialize` handshake
- `crates/mcpls-core/src/bridge/encoding.rs` — the module this spec documents
- `crates/mcpls-core/src/bridge/translator/encoding_ctx.rs` — consumer that orchestrates range
  conversion using this module's single-position primitives
