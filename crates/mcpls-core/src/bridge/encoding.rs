//! Position encoding conversion utilities.
//!
//! Handles conversion between MCP (1-based) and LSP (0-based) positions,
//! as well as UTF-8/UTF-16/UTF-32 encoding conversions.

use std::fmt;
use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};

use super::translator::{Position, Position2D};
use crate::spelling::{Spelled, spelled_enum};

spelled_enum! {
    /// Supported position encodings per LSP 3.17.
    ///
    /// Serializes as the LSP kind string (`"utf-8"`, `"utf-16"`, `"utf-32"`) and
    /// rejects any other string on deserialize.
    ///
    /// # Examples
    ///
    /// ```
    /// use mcpls_core::bridge::PositionEncoding;
    ///
    /// assert_eq!(PositionEncoding::from_lsp("utf-32"), Some(PositionEncoding::Utf32));
    /// assert!(PositionEncoding::try_from("utf-7".to_string()).is_err());
    /// ```
    #[derive(Default, Serialize, Deserialize)]
    #[serde(try_from = "String", into = "&'static str")]
    PositionEncoding {
        /// UTF-8 code units.
        #[default]
        Utf8 => "utf-8",
        /// UTF-16 code units (LSP default).
        Utf16 => "utf-16",
        /// UTF-32 code units (Unicode code points).
        Utf32 => "utf-32",
    }
}

/// A string that is not an LSP position encoding kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidPositionEncoding(String);

impl fmt::Display for InvalidPositionEncoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid position encoding '{}'; expected one of ",
            self.0
        )?;
        for (index, encoding) in PositionEncoding::ALL.iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            write!(f, "\"{encoding}\"")?;
        }
        Ok(())
    }
}

impl std::error::Error for InvalidPositionEncoding {}

impl PositionEncoding {
    /// Parse from LSP position encoding kind string.
    #[must_use]
    pub fn from_lsp(kind: &str) -> Option<Self> {
        Self::from_spelling(kind)
    }

    /// Code units `ch` takes in this encoding: the one width table every
    /// column scan of this module and its callers uses.
    pub(crate) const fn units_of(self, ch: char) -> usize {
        match self {
            Self::Utf8 => ch.len_utf8(),
            Self::Utf16 => ch.len_utf16(),
            Self::Utf32 => 1,
        }
    }

    /// Convert to the [`lsp_types::PositionEncodingKind`] sent in `initialize`.
    #[must_use]
    pub const fn to_kind(self) -> lsp_types::PositionEncodingKind {
        match self {
            Self::Utf8 => lsp_types::PositionEncodingKind::UTF8,
            Self::Utf16 => lsp_types::PositionEncodingKind::UTF16,
            Self::Utf32 => lsp_types::PositionEncodingKind::UTF32,
        }
    }
}

impl TryFrom<String> for PositionEncoding {
    type Error = InvalidPositionEncoding;

    fn try_from(kind: String) -> Result<Self, Self::Error> {
        Self::from_lsp(&kind).ok_or(InvalidPositionEncoding(kind))
    }
}

impl From<PositionEncoding> for &'static str {
    fn from(encoding: PositionEncoding) -> Self {
        encoding.as_str()
    }
}

/// Whether a column conversion preserved the exact character the caller named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnFidelity {
    /// The column is correct in the target encoding.
    Exact,
    /// The column could not be converted and was passed through as-is.
    PassedThrough,
}

/// A converted value together with whether its column conversion was exact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct Converted<T> {
    /// The converted value.
    pub value: T,
    /// Whether the column inside `value` is exact in the target encoding.
    pub fidelity: ColumnFidelity,
}

impl<T> Converted<T> {
    const fn exact(value: T) -> Self {
        Self {
            value,
            fidelity: ColumnFidelity::Exact,
        }
    }

    const fn passed_through(value: T) -> Self {
        Self {
            value,
            fidelity: ColumnFidelity::PassedThrough,
        }
    }
}

/// A 0-based line number, the LSP base.
///
/// A distinct type from the 1-based line of [`Position2D`] and
/// [`Position`], so the two bases cannot be mixed up. This module is the only
/// place that shifts between them.
///
/// # Examples
///
/// ```
/// use mcpls_core::bridge::LspLine;
///
/// assert_eq!(LspLine::new(0).get(), 0);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LspLine(u32);

impl LspLine {
    /// Wraps a 0-based line number.
    #[must_use]
    pub const fn new(line: u32) -> Self {
        Self(line)
    }

    /// The 0-based line number.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }

    /// The line named by a 1-based MCP line.
    #[must_use]
    pub(crate) const fn from_mcp(line: NonZeroU32) -> Self {
        Self(line.get().saturating_sub(1))
    }

    /// The 1-based MCP line number, saturating at `u32::MAX`.
    #[must_use]
    pub(crate) const fn to_mcp(self) -> NonZeroU32 {
        NonZeroU32::MIN.saturating_add(self.0)
    }

    /// Number of lines from `self` through `last`, both included; at least 1,
    /// also when `last` precedes `self`, and clamped at `u32::MAX`.
    ///
    /// # Examples
    ///
    /// ```
    /// use mcpls_core::bridge::LspLine;
    ///
    /// assert_eq!(LspLine::new(3).lines_through(LspLine::new(5)), 3);
    /// assert_eq!(LspLine::new(5).lines_through(LspLine::new(3)), 1);
    /// ```
    #[must_use]
    pub const fn lines_through(self, last: Self) -> u32 {
        last.0.saturating_sub(self.0).saturating_add(1)
    }

    /// The line `lines` further down, clamped at `u32::MAX`.
    ///
    /// # Examples
    ///
    /// ```
    /// use mcpls_core::bridge::LspLine;
    ///
    /// assert_eq!(LspLine::new(2).saturating_add(3), LspLine::new(5));
    /// assert_eq!(LspLine::new(u32::MAX).saturating_add(1), LspLine::new(u32::MAX));
    /// ```
    #[must_use]
    pub const fn saturating_add(self, lines: u32) -> Self {
        Self(self.0.saturating_add(lines))
    }
}

/// A 0-based UTF-16 column, the unit MCP columns are defined in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Utf16Column(u32);

impl Utf16Column {
    /// Wraps a 0-based UTF-16 column.
    #[must_use]
    pub const fn new(column: u32) -> Self {
        Self(column)
    }

    /// The 0-based UTF-16 column.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }

    /// The column named by a 1-based MCP character.
    #[must_use]
    pub(crate) const fn from_mcp(character: NonZeroU32) -> Self {
        Self(character.get().saturating_sub(1))
    }

    /// The 1-based MCP character, saturating at `u32::MAX`.
    #[must_use]
    pub(crate) const fn to_mcp(self) -> NonZeroU32 {
        NonZeroU32::MIN.saturating_add(self.0)
    }

    /// Byte offset of this column in `text`: the first character boundary at
    /// or after it, so a column inside a surrogate pair resolves to the end of
    /// that character.
    ///
    /// # Errors
    ///
    /// [`OffsetError::PastEnd`] when the column is beyond the end of `text`.
    ///
    /// # Examples
    ///
    /// ```
    /// use mcpls_core::bridge::Utf16Column;
    ///
    /// let text = "a\u{1F600}b";
    /// assert_eq!(Utf16Column::new(1).byte_offset_in(text), Ok(1));
    /// assert_eq!(Utf16Column::new(2).byte_offset_in(text), Ok(5));
    /// assert!(Utf16Column::new(9).byte_offset_in(text).is_err());
    /// ```
    pub fn byte_offset_in(self, text: &str) -> Result<usize, OffsetError> {
        ServerColumn::new(self.0, PositionEncoding::Utf16).byte_offset_in(text)
    }

    /// The column of byte offset `byte` in `text`: the test reference for
    /// [`LineIndex::utf16_at_byte`], which production code uses.
    #[cfg(test)]
    fn at_byte(text: &str, byte: usize) -> Result<Self, OffsetError> {
        ServerColumn::at_byte(text, byte, PositionEncoding::Utf16).map(|column| Self(column.units))
    }

    /// The start of the character of `line` that contains this column; a
    /// column past the end is the line end. A column inside a surrogate pair
    /// rounds down.
    pub(super) fn floor_byte_in(self, line: &str) -> ColumnBoundary {
        let mut total = 0;
        for step in steps(line, PositionEncoding::Utf16) {
            if (self.0 as usize) < step.after {
                return ColumnBoundary {
                    byte: step.start,
                    column: Self::saturating(step.before),
                };
            }
            total = step.after;
        }
        ColumnBoundary {
            byte: line.len(),
            column: Self::saturating(total),
        }
    }

    /// The first character boundary of `line` at or after this column,
    /// scanning forward from `from` and giving up (`None`) once more than
    /// `max_bytes` lie between them. A column past the line end is the line
    /// end; a column inside a surrogate pair rounds up.
    pub(super) fn ceil_byte_in(
        self,
        line: &str,
        from: ColumnBoundary,
        max_bytes: usize,
    ) -> Option<usize> {
        let wanted = self.0 as usize;
        let base = from.column.0 as usize;
        if base >= wanted {
            return Some(from.byte);
        }
        let rest = line.get(from.byte..).unwrap_or_default();
        for step in steps(rest, PositionEncoding::Utf16) {
            let byte = from.byte.saturating_add(step.end);
            if base.saturating_add(step.after) >= wanted {
                return Some(byte);
            }
            if step.end > max_bytes {
                return None;
            }
        }
        Some(line.len())
    }

    /// Most UTF-8 bytes `self` UTF-16 units can span, so a scan that must
    /// reach this column never needs to look further.
    pub(super) const fn max_utf8_prefix_bytes(self) -> usize {
        (self.0 as usize).saturating_mul(MAX_UTF8_BYTES_PER_UTF16_UNIT)
    }

    fn saturating(units: usize) -> Self {
        Self(u32::try_from(units).unwrap_or(u32::MAX))
    }
}

/// Most bytes one UTF-16 unit can take in UTF-8 (a BMP character is 3 bytes
/// for 1 unit).
const MAX_UTF8_BYTES_PER_UTF16_UNIT: usize = 3;

/// A character boundary of a line with the UTF-16 column before it.
#[derive(Debug, Clone, Copy)]
pub(super) struct ColumnBoundary {
    pub(super) byte: usize,
    pub(super) column: Utf16Column,
}

/// One character of a scanned text with its place in bytes and units.
struct Step {
    start: usize,
    end: usize,
    before: usize,
    after: usize,
}

/// Walks `text` once, giving each character's byte span and the units of
/// `encoding` before and after it; the single walk every scan here shares.
fn steps(text: &str, encoding: PositionEncoding) -> impl Iterator<Item = Step> + '_ {
    text.char_indices()
        .scan(0_usize, move |units, (start, ch)| {
            let before = *units;
            *units = before.saturating_add(encoding.units_of(ch));
            #[cfg(test)]
            work::note(ch.len_utf8());
            Some(Step {
                start,
                end: start.saturating_add(ch.len_utf8()),
                before,
                after: *units,
            })
        })
}

/// Bytes walked by `steps` on this thread, so tests can bound the work of
/// position conversion without timing it.
#[cfg(test)]
pub mod work {
    use std::cell::Cell;

    thread_local! {
        static BYTES: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn note(bytes: usize) {
        BYTES.with(|total| total.set(total.get().saturating_add(bytes)));
    }

    /// The bytes walked since the last call, resetting the count.
    pub fn take() -> usize {
        BYTES.with(|total| total.replace(0))
    }
}

/// Bytes between two checkpoints of a [`LineIndex`], and so about the most one
/// lookup walks.
const CHECKPOINT_STRIDE: usize = 1024;

/// A character boundary of a line with the UTF-16 and UTF-32 units before it.
#[derive(Debug, Clone, Copy, Default)]
struct Checkpoint {
    byte: usize,
    utf16: usize,
    utf32: usize,
}

impl Checkpoint {
    /// Units of `encoding` before this boundary.
    const fn units(self, encoding: PositionEncoding) -> usize {
        match encoding {
            PositionEncoding::Utf8 => self.byte,
            PositionEncoding::Utf16 => self.utf16,
            PositionEncoding::Utf32 => self.utf32,
        }
    }
}

/// One line with checkpoints every [`CHECKPOINT_STRIDE`] bytes, so converting
/// many columns of a long line costs one walk of it plus a bounded walk per
/// column instead of a walk from the start per column.
#[derive(Debug)]
pub(super) struct LineIndex<S> {
    text: S,
    /// Ascending; the first entry is the line start.
    checkpoints: Vec<Checkpoint>,
}

impl<S: AsRef<str>> LineIndex<S> {
    /// Indexes `text` in one walk.
    #[must_use]
    pub(super) fn new(text: S) -> Self {
        let mut checkpoints = vec![Checkpoint::default()];
        let mut current = Checkpoint::default();
        let mut next = CHECKPOINT_STRIDE;
        for step in steps(text.as_ref(), PositionEncoding::Utf16) {
            if step.start >= next {
                checkpoints.push(Checkpoint {
                    byte: step.start,
                    ..current
                });
                next = step.start.saturating_add(CHECKPOINT_STRIDE);
            }
            current.utf16 = step.after;
            current.utf32 = current.utf32.saturating_add(1);
        }
        Self { text, checkpoints }
    }

    /// The indexed line.
    #[must_use]
    pub(super) fn text(&self) -> &str {
        self.text.as_ref()
    }

    /// The last checkpoint `within` holds for; it holds for a prefix of them.
    fn checkpoint(&self, within: impl Fn(Checkpoint) -> bool) -> Checkpoint {
        let index = self
            .checkpoints
            .partition_point(|checkpoint| within(*checkpoint));
        index
            .checked_sub(1)
            .and_then(|index| self.checkpoints.get(index))
            .copied()
            .unwrap_or_default()
    }

    /// As `ServerColumn::byte_offset_in`, walking from the nearest checkpoint.
    pub(super) fn byte_of(&self, column: ServerColumn) -> Result<usize, OffsetError> {
        let text = self.text();
        if column.encoding == PositionEncoding::Utf8 {
            return column.byte_offset_in(text);
        }
        let wanted = column.units as usize;
        let from = self.checkpoint(|c| c.units(column.encoding) <= wanted);
        let base = from.units(column.encoding);
        let rest = text.get(from.byte..).unwrap_or_default();
        match scan_units(rest, wanted.saturating_sub(base), column.encoding) {
            Ok(byte) => Ok(from.byte.saturating_add(byte)),
            Err(OffsetError::PastEnd { len, .. }) => Err(OffsetError::PastEnd {
                offset: wanted,
                len: base.saturating_add(len),
            }),
            Err(error) => Err(error),
        }
    }

    /// The column of byte offset `byte`, in `encoding`'s units.
    ///
    /// # Errors
    ///
    /// [`OffsetError::PastEnd`] if `byte` exceeds the line,
    /// [`OffsetError::InsideCharacter`] if it is not on a character boundary,
    /// and [`OffsetError::TooLong`] if the column does not fit in `u32`.
    pub(super) fn units_at(
        &self,
        byte: usize,
        encoding: PositionEncoding,
    ) -> Result<u32, OffsetError> {
        let text = self.text();
        if byte > text.len() {
            return Err(OffsetError::PastEnd {
                offset: byte,
                len: text.len(),
            });
        }
        // A server-reported offset is untrusted, so the boundary is checked
        // rather than assumed.
        if !text.is_char_boundary(byte) {
            return Err(OffsetError::InsideCharacter(byte));
        }
        let units = if encoding == PositionEncoding::Utf8 {
            byte
        } else {
            let from = self.checkpoint(|c| c.byte <= byte);
            let walked = text.get(from.byte..byte).unwrap_or_default();
            let tail = steps(walked, encoding).last().map_or(0, |step| step.after);
            from.units(encoding).saturating_add(tail)
        };
        u32::try_from(units).map_err(|_| OffsetError::TooLong)
    }

    /// The UTF-16 column of byte offset `byte`; errors as [`Self::units_at`].
    pub(super) fn utf16_at_byte(&self, byte: usize) -> Result<Utf16Column, OffsetError> {
        self.units_at(byte, PositionEncoding::Utf16)
            .map(Utf16Column::new)
    }
}

/// A 0-based column in the units of the encoding a server negotiated.
///
/// Carries its encoding, so a column cannot be resolved against text with
/// another encoding's units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ServerColumn {
    units: u32,
    encoding: PositionEncoding,
}

impl ServerColumn {
    /// Wraps `units` code units of `encoding`.
    pub(crate) const fn new(units: u32, encoding: PositionEncoding) -> Self {
        Self { units, encoding }
    }

    /// Byte offset of this column in `text`.
    ///
    /// For UTF-16 and UTF-32, a column inside a multi-unit character resolves
    /// to the next character boundary.
    ///
    /// # Errors
    ///
    /// [`OffsetError::PastEnd`] (with `len` in this column's units) beyond the
    /// end of `text`, and [`OffsetError::InsideCharacter`] for a UTF-8 column
    /// that is not on a character boundary.
    pub(crate) fn byte_offset_in(self, text: &str) -> Result<usize, OffsetError> {
        let wanted = self.units as usize;
        match self.encoding {
            PositionEncoding::Utf8 => {
                if wanted > text.len() {
                    return Err(OffsetError::PastEnd {
                        offset: wanted,
                        len: text.len(),
                    });
                }
                // A UTF-8 column *is* a byte offset taken from untrusted input; it
                // must land on a boundary before any caller slices `text` with it.
                if !text.is_char_boundary(wanted) {
                    return Err(OffsetError::InsideCharacter(wanted));
                }
                Ok(wanted)
            }
            PositionEncoding::Utf16 | PositionEncoding::Utf32 => {
                scan_units(text, wanted, self.encoding)
            }
        }
    }

    /// The column of byte offset `byte` in `text`, in `encoding`'s units: the
    /// full-prefix walk [`LineIndex::units_at`] is checked against.
    #[cfg(test)]
    fn at_byte(text: &str, byte: usize, encoding: PositionEncoding) -> Result<Self, OffsetError> {
        if byte > text.len() {
            return Err(OffsetError::PastEnd {
                offset: byte,
                len: text.len(),
            });
        }
        // `text[..byte]` would panic mid-character; a server-reported offset is
        // untrusted, so the boundary is checked rather than assumed.
        let Some(prefix) = text.get(..byte) else {
            return Err(OffsetError::InsideCharacter(byte));
        };
        let units = match encoding {
            PositionEncoding::Utf8 => byte,
            PositionEncoding::Utf16 | PositionEncoding::Utf32 => {
                prefix.chars().map(|ch| encoding.units_of(ch)).sum()
            }
        };
        let units = u32::try_from(units).map_err(|_| OffsetError::TooLong)?;
        Ok(Self::new(units, encoding))
    }
}

/// Walks `text` once, returning the first boundary at or after `wanted`
/// units, or `text.len()` when `wanted` equals the total unit count.
fn scan_units(text: &str, wanted: usize, encoding: PositionEncoding) -> Result<usize, OffsetError> {
    let mut units = 0usize;
    for step in steps(text, encoding) {
        if step.before >= wanted {
            return Ok(step.start);
        }
        units = step.after;
    }
    if units == wanted {
        Ok(text.len())
    } else {
        Err(OffsetError::PastEnd {
            offset: wanted,
            len: units,
        })
    }
}

/// Convert MCP position (1-based) to LSP position (0-based), translating the
/// character column into `encoding`'s units.
///
/// MCP character columns are defined in UTF-16 code units -- the LSP default
/// and what nearly every server negotiates -- so `PositionEncoding::Utf16`
/// is a pure line/column offset with no further work, and column 0 is
/// identical in every encoding. Otherwise `line` (the target 0-based LSP line,
/// without a line terminator) is used to re-derive the column in `encoding`'s
/// units; a column past the end of the line clamps to the line length, per LSP
/// 3.17. If `line` is unavailable (e.g. the file could not be read) or the
/// column lands inside a multi-unit character, the raw MCP character is used
/// unconverted rather than failing the request, and the result's
/// [`Converted::fidelity`] is [`ColumnFidelity::PassedThrough`].
pub(super) fn mcp_to_lsp_position<S: AsRef<str>>(
    position: Position,
    line: Option<&LineIndex<S>>,
    encoding: PositionEncoding,
) -> Converted<lsp_types::Position> {
    let column = to_server_column(position.lsp_character(), line, encoding);
    Converted {
        value: lsp_types::Position {
            line: position.lsp_line().get(),
            character: column.value.units,
        },
        fidelity: column.fidelity,
    }
}

/// Convert LSP position (0-based, in `encoding`'s units) to MCP position
/// (1-based, UTF-16 code units).
///
/// The inverse of [`mcp_to_lsp_position`]; see its docs for the fast path
/// and fallback behavior. `character == u32::MAX`, the LSP "end of line"
/// idiom, is always [`ColumnFidelity::Exact`] and returned unchanged.
pub(super) fn lsp_to_mcp_position<S: AsRef<str>>(
    pos: lsp_types::Position,
    line: Option<&LineIndex<S>>,
    encoding: PositionEncoding,
) -> Converted<Position2D> {
    let column = to_utf16_column(ServerColumn::new(pos.character, encoding), line);
    Converted {
        value: Position2D::from_lsp(LspLine::new(pos.line), column.value),
        fidelity: column.fidelity,
    }
}

/// The column `column` names in `encoding`'s units, re-derived from `line`.
fn to_server_column<S: AsRef<str>>(
    column: Utf16Column,
    line: Option<&LineIndex<S>>,
    encoding: PositionEncoding,
) -> Converted<ServerColumn> {
    let converted = convert_column(column.get(), line, PositionEncoding::Utf16, encoding);
    Converted {
        value: ServerColumn::new(converted.value, encoding),
        fidelity: converted.fidelity,
    }
}

/// The UTF-16 column `column` names, re-derived from `line`; the LSP "end
/// of line" column `u32::MAX` is exact in every encoding.
fn to_utf16_column<S: AsRef<str>>(
    column: ServerColumn,
    line: Option<&LineIndex<S>>,
) -> Converted<Utf16Column> {
    let converted = if column.units == u32::MAX {
        Converted::exact(u32::MAX)
    } else {
        convert_column(column.units, line, column.encoding, PositionEncoding::Utf16)
    };
    Converted {
        value: Utf16Column::new(converted.value),
        fidelity: converted.fidelity,
    }
}

/// Re-derive a 0-based `column` from `from` units into `to` units, deciding
/// fidelity in one place for both conversion directions. The only code that
/// reinterprets a passed-through column; reached only through
/// [`to_server_column`] and [`to_utf16_column`], which keep the units typed.
fn convert_column<S: AsRef<str>>(
    column: u32,
    line: Option<&LineIndex<S>>,
    from: PositionEncoding,
    to: PositionEncoding,
) -> Converted<u32> {
    if from == to || column == 0 {
        return Converted::exact(column);
    }
    let Some(line) = line else {
        return Converted::passed_through(column);
    };

    let located = line.byte_of(ServerColumn::new(column, from));
    if let Ok(byte_offset) = located
        && let Some(converted) = exact_character(line, byte_offset, column, from, to)
    {
        return Converted::exact(converted);
    }
    if matches!(located, Err(OffsetError::PastEnd { .. }))
        && let Ok(clamped) = line.units_at(line.text().len(), to)
    {
        // A server column past its own line end means its text differs from ours.
        return if from == PositionEncoding::Utf16 {
            Converted::exact(clamped)
        } else {
            Converted {
                value: clamped,
                fidelity: ColumnFidelity::PassedThrough,
            }
        };
    }
    Converted::passed_through(column)
}

/// Re-express `byte_offset` in `to` units, requiring that `column` in `from`
/// units named exactly that offset.
///
/// `ServerColumn::byte_offset_in` finds the byte boundary at
/// or after the requested offset, so a column inside a multi-unit character
/// (e.g. a UTF-16 surrogate pair) resolves to the *next* boundary instead of
/// erroring. Round-tripping through `from` detects that case, and `None`
/// tells the caller to fall back rather than use a rounded-forward position.
fn exact_character<S: AsRef<str>>(
    line: &LineIndex<S>,
    byte_offset: usize,
    column: u32,
    from: PositionEncoding,
    to: PositionEncoding,
) -> Option<u32> {
    if line.units_at(byte_offset, from).ok()? != column {
        return None;
    }
    line.units_at(byte_offset, to).ok()
}

/// Byte offsets for a chosen set of [`ServerColumn`]s into one label,
/// resolved in a single pass over the label per encoding.
///
/// Resolves signature-help parameter labels given as offset pairs
/// (`ParameterInformationLabel::Tuple`). Each offset carries its encoding, so
/// units of one encoding are never read as another's. Per-pair scans would
/// cost O(label) each, which a server naming many parameters could amplify; a
/// full per-unit table would cost memory proportional to the label. This keeps
/// one entry per distinct requested offset.
#[derive(Debug)]
pub(super) struct LabelOffsets<'a> {
    label: &'a str,
    /// One table per encoding that has requested offsets.
    resolved: Vec<(PositionEncoding, UnitTable)>,
}

/// `(unit offset, byte offset)` sorted by unit; the byte offset is `None` for
/// an offset out of range or inside a multi-unit character.
type UnitTable = Vec<(u32, Option<usize>)>;

impl<'a> LabelOffsets<'a> {
    /// Resolves each of `offsets` against `label` in its own encoding.
    #[must_use]
    pub(super) fn new(label: &'a str, offsets: impl IntoIterator<Item = ServerColumn>) -> Self {
        let offsets: Vec<ServerColumn> = offsets.into_iter().collect();
        let resolved = PositionEncoding::ALL
            .into_iter()
            .filter_map(|encoding| {
                let mut wanted: Vec<u32> = offsets
                    .iter()
                    .filter(|column| column.encoding == encoding)
                    .map(|column| column.units)
                    .collect();
                wanted.sort_unstable();
                wanted.dedup();
                (!wanted.is_empty())
                    .then(|| (encoding, resolve_label_units(label, &wanted, encoding)))
            })
            .collect();
        Self { label, resolved }
    }

    /// The substring of the indexed label between `start` (inclusive) and
    /// `end` (exclusive). `None` when either column was not among those
    /// requested, is out of range or inside a multi-unit character, or
    /// `start` is after `end`.
    #[must_use]
    pub(super) fn substring(&self, start: ServerColumn, end: ServerColumn) -> Option<&'a str> {
        let at = |column: ServerColumn| {
            let (_, table) = self
                .resolved
                .iter()
                .find(|(encoding, _)| *encoding == column.encoding)?;
            let index = table
                .binary_search_by_key(&column.units, |&(offset, _)| offset)
                .ok()?;
            table.get(index)?.1
        };
        self.label.get(at(start)?..at(end)?)
    }
}

/// Resolves the sorted, deduplicated `wanted` unit offsets of `label` in
/// `encoding` to byte offsets in one pass.
fn resolve_label_units(label: &str, wanted: &[u32], encoding: PositionEncoding) -> UnitTable {
    let mut resolved = Vec::with_capacity(wanted.len());
    let mut next = 0;
    let mut settle = |unit: usize, byte: usize| {
        while let Some(&offset) = wanted.get(next) {
            if offset as usize > unit {
                break;
            }
            resolved.push((offset, (offset as usize == unit).then_some(byte)));
            next = next.saturating_add(1);
        }
    };
    let mut unit = 0;
    for step in steps(label, encoding) {
        settle(step.before, step.start);
        unit = step.after;
    }
    settle(unit, label.len());
    resolved.extend(
        wanted
            .get(next..)
            .unwrap_or_default()
            .iter()
            .map(|&offset| (offset, None)),
    );
    resolved
}

/// Why an offset has no counterpart in the other unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum OffsetError {
    /// The offset is beyond the end of the text; `len` is the text length in
    /// the unit of the failed conversion's input.
    #[error("offset {offset} is past the end ({len})")]
    PastEnd {
        /// The requested offset.
        offset: usize,
        /// The text length in the same unit as `offset`.
        len: usize,
    },
    /// The byte offset is not on a character boundary.
    #[error("offset {0} is inside a character")]
    InsideCharacter(usize),
    /// The converted offset does not fit in `u32`.
    #[error("line longer than u32::MAX code units")]
    TooLong,
}

#[cfg(test)]
mod column_acceptance_tests;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_string_kind_and_enum_round_trip_for_every_encoding() {
        for encoding in PositionEncoding::ALL {
            let kind = encoding.as_str();
            assert_eq!(PositionEncoding::try_from(kind.to_string()), Ok(encoding));
            assert_eq!(<&str>::from(encoding), kind);
            assert_eq!(encoding.to_kind().as_str(), kind);
        }
    }

    #[test]
    fn test_invalid_encoding_error_lists_valid_values() {
        let err = PositionEncoding::try_from("utf-7".to_string())
            .unwrap_err()
            .to_string();
        assert!(err.contains("utf-7"));
        for encoding in PositionEncoding::ALL {
            assert!(err.contains(encoding.as_str()), "{err}");
        }
    }

    fn label_substring(
        label: &str,
        start: u32,
        end: u32,
        encoding: PositionEncoding,
    ) -> Option<&str> {
        let start = ServerColumn::new(start, encoding);
        let end = ServerColumn::new(end, encoding);
        LabelOffsets::new(label, [start, end]).substring(start, end)
    }

    #[test]
    fn test_label_substring_resolves_mixed_encodings_per_column() {
        let label = "é𝄞xy";
        let utf8 = ServerColumn::new(6, PositionEncoding::Utf8);
        let utf16 = ServerColumn::new(5, PositionEncoding::Utf16);
        let utf32 = ServerColumn::new(4, PositionEncoding::Utf32);
        let offsets = LabelOffsets::new(label, [utf8, utf16, utf32]);
        assert_eq!(offsets.substring(utf8, utf16), Some("xy"));
        assert_eq!(offsets.substring(utf8, utf32), Some("xy"));
        assert_eq!(offsets.substring(utf16, utf16), Some(""));
        let unrequested = ServerColumn::new(6, PositionEncoding::Utf16);
        assert_eq!(offsets.substring(utf8, unrequested), None);
    }

    #[test]
    fn test_label_substring_resolves_offsets_per_encoding() {
        let label = "é𝄞xy";
        for (encoding, start, end) in [
            (PositionEncoding::Utf8, 6, 8),
            (PositionEncoding::Utf16, 3, 5),
            (PositionEncoding::Utf32, 2, 4),
        ] {
            assert_eq!(
                label_substring(label, start, end, encoding),
                Some("xy"),
                "{encoding:?}"
            );
            assert_eq!(label_substring(label, 0, 0, encoding), Some(""));
        }
    }

    #[test]
    fn test_label_substring_rejects_invalid_offsets() {
        let label = "é𝄞x";
        assert_eq!(label_substring(label, 0, 99, PositionEncoding::Utf16), None);
        assert_eq!(label_substring(label, 0, 99, PositionEncoding::Utf8), None);
        assert_eq!(label_substring(label, 3, 1, PositionEncoding::Utf16), None);
        assert_eq!(label_substring(label, 4, 3, PositionEncoding::Utf8), None);
        // Mid-character: inside `é` (UTF-8) and inside the surrogate pair (UTF-16).
        assert_eq!(label_substring(label, 1, 2, PositionEncoding::Utf8), None);
        assert_eq!(label_substring(label, 0, 2, PositionEncoding::Utf16), None);
    }

    fn lsp_at(
        line: u32,
        character: u32,
        line_text: Option<&str>,
        encoding: PositionEncoding,
    ) -> Converted<lsp_types::Position> {
        let line_index = line_text.map(LineIndex::new);
        mcp_to_lsp_position(Position::at(line, character), line_index.as_ref(), encoding)
    }

    fn mcp_at(
        line: u32,
        character: u32,
        line_text: Option<&str>,
        encoding: PositionEncoding,
    ) -> Converted<(u32, u32)> {
        let converted = lsp_to_mcp_position(
            lsp_types::Position { line, character },
            line_text.map(LineIndex::new).as_ref(),
            encoding,
        );
        Converted {
            value: (
                converted.value.line().get(),
                converted.value.character().get(),
            ),
            fidelity: converted.fidelity,
        }
    }

    #[test]
    fn test_mcp_to_lsp_position() {
        let lsp_pos = lsp_at(1, 1, None, PositionEncoding::Utf16).value;
        assert_eq!(lsp_pos.line, 0);
        assert_eq!(lsp_pos.character, 0);

        let lsp_pos = lsp_at(10, 5, None, PositionEncoding::Utf16).value;
        assert_eq!(lsp_pos.line, 9);
        assert_eq!(lsp_pos.character, 4);
    }

    #[test]
    fn test_lsp_to_mcp_position() {
        let (line, char) = mcp_at(0, 0, None, PositionEncoding::Utf16).value;
        assert_eq!(line, 1);
        assert_eq!(char, 1);

        let (line, char) = mcp_at(9, 4, None, PositionEncoding::Utf16).value;
        assert_eq!(line, 10);
        assert_eq!(char, 5);
    }

    #[test]
    fn test_roundtrip() {
        for line in 1..100 {
            for char in 1..100 {
                let lsp_pos = lsp_at(line, char, None, PositionEncoding::Utf16).value;
                let mcp =
                    lsp_to_mcp_position(lsp_pos, None::<&LineIndex<&str>>, PositionEncoding::Utf16)
                        .value;
                assert_eq!(mcp, Position2D::at(line, char));
            }
        }
    }

    /// Requirement: UTF-16 negotiated encoding must be byte-for-byte
    /// identical to the pre-negotiation behavior, even when `line_text` is
    /// supplied and contains multi-byte characters -- the fast path must
    /// never consult it.
    #[test]
    fn test_utf16_negotiated_ignores_line_text() {
        let line_text = "let 😀 = \"héllo\";";
        let lsp_pos = lsp_at(1, 6, Some(line_text), PositionEncoding::Utf16).value;
        assert_eq!(lsp_pos.character, 5);

        let (_, mcp_char) = mcp_at(0, 5, Some(line_text), PositionEncoding::Utf16).value;
        assert_eq!(mcp_char, 6);
    }

    /// A UTF-8 negotiated server counts columns in bytes. `héllo` has one
    /// multi-byte character (`é`, 2 bytes in UTF-8, 1 UTF-16 unit): the MCP
    /// (UTF-16) column after `é` must be re-derived as one byte further in
    /// UTF-8 terms.
    #[test]
    fn test_mcp_to_lsp_position_utf8_negotiated_multibyte() {
        let line_text = "héllo";
        // 1-based MCP column 3 sits right after "hé" (2 UTF-16 units).
        let lsp_pos = lsp_at(1, 3, Some(line_text), PositionEncoding::Utf8).value;
        // In UTF-8 bytes, "hé" is 3 bytes (h=1, é=2).
        assert_eq!(lsp_pos.character, 3);
    }

    #[test]
    fn test_lsp_to_mcp_position_utf8_negotiated_multibyte() {
        let line_text = "héllo";
        // LSP (UTF-8 byte) position 3 = right after "hé".
        let (_, mcp_char) = mcp_at(0, 3, Some(line_text), PositionEncoding::Utf8).value;
        // In UTF-16 units, "hé" is 2 units (h=1, é=1).
        assert_eq!(mcp_char, 3);
    }

    #[test]
    fn test_mcp_to_lsp_position_ascii_identical_across_encodings() {
        let line_text = "let x = 5;";
        for encoding in [
            PositionEncoding::Utf8,
            PositionEncoding::Utf16,
            PositionEncoding::Utf32,
        ] {
            let pos = lsp_at(1, 5, Some(line_text), encoding).value;
            assert_eq!(
                pos.character, 4,
                "encoding {encoding:?} must agree on ASCII"
            );
        }
    }

    /// An out-of-bounds MCP character (e.g. stale client-side coordinates)
    /// clamps to the line length in the *target* encoding's units (LSP 3.17)
    /// rather than erroring or passing through: `"éééé"` is 4 UTF-16 units
    /// but 8 bytes.
    #[test]
    fn test_mcp_to_lsp_position_past_end_of_line_clamps_exactly() {
        for (text, column, expected) in [("short", 1000, 5), ("éééé", 6, 8)] {
            let pos = lsp_at(1, column, Some(text), PositionEncoding::Utf8);
            assert_eq!(pos.value.character, expected, "{text}");
            assert_eq!(pos.fidelity, ColumnFidelity::Exact, "{text}");
        }
    }

    #[test]
    fn test_lsp_to_mcp_position_past_end_of_line_clamps_but_is_flagged_as_stale_text() {
        let pos = mcp_at(0, 100, Some("éééé"), PositionEncoding::Utf8);
        assert_eq!(pos.value, (1, 5));
        assert_eq!(pos.fidelity, ColumnFidelity::PassedThrough);
    }

    #[test]
    fn test_mcp_to_lsp_position_missing_line_text_passes_through_flagged() {
        let pos = lsp_at(1, 4, None, PositionEncoding::Utf8);
        assert_eq!(pos.value.character, 3);
        assert_eq!(pos.fidelity, ColumnFidelity::PassedThrough);
    }

    #[test]
    fn test_column_zero_is_exact_without_line_text_in_both_directions() {
        let to_lsp = lsp_at(3, 1, None, PositionEncoding::Utf8);
        assert_eq!(to_lsp.value.character, 0);
        assert_eq!(to_lsp.fidelity, ColumnFidelity::Exact);

        let to_mcp = mcp_at(2, 0, None, PositionEncoding::Utf32);
        assert_eq!(to_mcp.value, (3, 1));
        assert_eq!(to_mcp.fidelity, ColumnFidelity::Exact);
    }

    #[test]
    fn test_lsp_to_mcp_position_missing_line_text_passes_through_flagged() {
        let pos = mcp_at(0, 4, None, PositionEncoding::Utf8);
        assert_eq!(pos.value, (1, 5));
        assert_eq!(pos.fidelity, ColumnFidelity::PassedThrough);
    }

    #[test]
    fn test_utf16_is_always_exact() {
        let pos = lsp_at(1, 500, Some("x"), PositionEncoding::Utf16);
        assert_eq!(pos.value.character, 499);
        assert_eq!(pos.fidelity, ColumnFidelity::Exact);
    }

    #[test]
    fn test_position_encoding_parsing() {
        assert_eq!(
            PositionEncoding::from_lsp("utf-8"),
            Some(PositionEncoding::Utf8)
        );
        assert_eq!(
            PositionEncoding::from_lsp("utf-16"),
            Some(PositionEncoding::Utf16)
        );
        assert_eq!(
            PositionEncoding::from_lsp("utf-32"),
            Some(PositionEncoding::Utf32)
        );
        assert_eq!(PositionEncoding::from_lsp("invalid"), None);
    }

    fn units_at(encoding: PositionEncoding, text: &str, byte: usize) -> Result<u32, OffsetError> {
        ServerColumn::at_byte(text, byte, encoding).map(|column| column.units)
    }

    fn byte_of(encoding: PositionEncoding, text: &str, units: u32) -> Result<usize, OffsetError> {
        ServerColumn::new(units, encoding).byte_offset_in(text)
    }

    #[test]
    fn test_utf8_encoding() {
        let converter = PositionEncoding::Utf8;
        let text = "Hello, world!";

        let char_offset = units_at(converter, text, 7).unwrap();
        assert_eq!(char_offset, 7);

        let byte_offset = byte_of(converter, text, 7).unwrap();
        assert_eq!(byte_offset, 7);
    }

    #[test]
    fn test_utf16_encoding_with_emoji() {
        let converter = PositionEncoding::Utf16;
        let text = "Hello 😀 world";

        let char_offset = units_at(converter, text, 6).unwrap();
        assert_eq!(char_offset, 6);

        let char_offset = units_at(converter, text, 10).unwrap();
        assert_eq!(char_offset, 8);

        let byte_offset = byte_of(converter, text, 6).unwrap();
        assert_eq!(byte_offset, 6);

        let byte_offset = byte_of(converter, text, 8).unwrap();
        assert_eq!(byte_offset, 10);
    }

    #[test]
    fn test_utf16_encoding_roundtrip() {
        let converter = PositionEncoding::Utf16;
        let text = "Hello 🌍 world!";

        for byte_idx in [0, 6, 10, 11] {
            let char_offset = units_at(converter, text, byte_idx).unwrap();
            let back_to_byte = byte_of(converter, text, char_offset).unwrap();
            assert_eq!(byte_idx, back_to_byte);
        }
    }

    #[test]
    fn test_utf32_encoding() {
        let converter = PositionEncoding::Utf32;
        let text = "Hello 😀 world";

        let char_offset = units_at(converter, text, 6).unwrap();
        assert_eq!(char_offset, 6);

        let char_offset = units_at(converter, text, 10).unwrap();
        assert_eq!(char_offset, 7);

        let byte_offset = byte_of(converter, text, 7).unwrap();
        assert_eq!(byte_offset, 10);
    }

    #[test]
    fn test_encoding_edge_cases() {
        let converter = PositionEncoding::Utf8;

        assert!(units_at(converter, "test", 100).is_err());
        assert!(byte_of(converter, "test", 100).is_err());

        let end_offset = units_at(converter, "test", 4).unwrap();
        assert_eq!(end_offset, 4);
    }

    /// C1 regression: a byte offset that lands mid-character must error, not
    /// panic. `"héllo"` encodes `é` as the 2 bytes `0xC3 0xA9`; byte offset 2
    /// sits between them. Before the boundary guard this reached
    /// `text[..2].encode_utf16().count()` and panicked.
    #[test]
    fn test_byte_offset_to_character_mid_char_boundary_does_not_panic() {
        let text = "héllo";
        let byte_offset = 2; // inside 'é', not on a char boundary

        for encoding in [
            PositionEncoding::Utf8,
            PositionEncoding::Utf16,
            PositionEncoding::Utf32,
        ] {
            let converter = encoding;
            assert!(
                units_at(converter, text, byte_offset).is_err(),
                "encoding {encoding:?} must reject a mid-character byte offset instead of panicking"
            );
        }
    }

    /// C1 regression, `mcp_to_lsp_position`/`lsp_to_mcp_position` level: a
    /// UTF-8-negotiated conversion whose intermediate byte offset lands
    /// mid-character must fall back to the raw value, flagged, rather than
    /// propagate a panic.
    #[test]
    fn test_lsp_to_mcp_position_utf8_mid_char_lsp_offset_falls_back() {
        let line_text = "héllo";
        let converted = mcp_at(0, 2, Some(line_text), PositionEncoding::Utf8);
        assert_eq!(converted.value.1, 3); // pos.character + 1, the raw fallback
        assert_eq!(converted.fidelity, ColumnFidelity::PassedThrough);
    }

    /// Astral (non-BMP) characters on the UTF-8 negotiated path: `𝄞` (U+1D11E,
    /// the musical G-clef) is 4 bytes in UTF-8 and 2 UTF-16 code units (a
    /// surrogate pair).
    #[test]
    fn test_mcp_to_lsp_position_utf8_negotiated_astral_char() {
        let line_text = "𝄞x";
        // 1-based MCP column 3 sits right after the surrogate pair (2 UTF-16
        // units) + 1 for 1-based indexing.
        let lsp_pos = lsp_at(1, 3, Some(line_text), PositionEncoding::Utf8).value;
        assert_eq!(lsp_pos.character, 4); // 4 UTF-8 bytes for the astral char

        let (_, mcp_char) = mcp_at(0, 4, Some(line_text), PositionEncoding::Utf8).value;
        assert_eq!(mcp_char, 3);
    }

    /// Copilot review finding: an MCP character offset landing inside a
    /// UTF-16 surrogate pair (e.g. a client miscounting an astral character)
    /// must fall back to the raw offset, not silently round forward to the
    /// byte offset *after* the whole character. `𝄞` (U+1D11E) is a surrogate
    /// pair (2 UTF-16 units); MCP column 2 (1-based) sits between them.
    #[test]
    fn test_mcp_to_lsp_position_mid_surrogate_falls_back() {
        let line_text = "𝄞x";
        let lsp_pos = lsp_at(1, 2, Some(line_text), PositionEncoding::Utf8);
        // Falls back to the raw (unconverted) MCP character rather than
        // rounding forward to byte offset 4 (right after the astral char).
        assert_eq!(lsp_pos.value.character, 1);
        assert_eq!(lsp_pos.fidelity, ColumnFidelity::PassedThrough);
    }

    /// CRLF line endings: `line_text` (as sourced by callers via `str::lines`)
    /// never includes the terminator, so conversion math is identical to the
    /// LF case -- this locks in that CRLF content doesn't shift columns.
    #[test]
    fn test_mcp_to_lsp_position_utf8_negotiated_crlf_line_text() {
        let line_text = "héllo"; // as it would be yielded by "héllo\r\n".lines()
        let lsp_pos = lsp_at(1, 3, Some(line_text), PositionEncoding::Utf8).value;
        assert_eq!(lsp_pos.character, 3);
    }

    /// Issue #413: LSP 3.17 permits `character: u32::MAX` as an idiom for
    /// "end of line". A plain `+ 1` on that value overflows; `saturating_add`
    /// must clamp to `u32::MAX` instead of panicking or wrapping to 0.
    #[test]
    fn test_lsp_to_mcp_position_character_max_does_not_overflow() {
        let (_, mcp_char) = mcp_at(0, u32::MAX, None, PositionEncoding::Utf16).value;
        assert_eq!(mcp_char, u32::MAX);
    }

    /// The `u32::MAX` end-of-line sentinel is exact in every encoding, with
    /// or without line text.
    #[test]
    fn test_lsp_to_mcp_position_character_max_is_exact_for_non_utf16() {
        for line_text in [None, Some("héllo")] {
            let converted = mcp_at(0, u32::MAX, line_text, PositionEncoding::Utf8);
            assert_eq!(converted.value.1, u32::MAX);
            assert_eq!(converted.fidelity, ColumnFidelity::Exact);
        }
    }

    /// Issue #413: same overflow hazard on `pos.line`, since it also comes
    /// directly from the untrusted LSP server.
    #[test]
    fn test_lsp_to_mcp_position_line_max_does_not_overflow() {
        let (mcp_line, _) = mcp_at(u32::MAX, 0, None, PositionEncoding::Utf16).value;
        assert_eq!(mcp_line, u32::MAX);
    }

    /// Issue #413: both components at `u32::MAX` simultaneously.
    #[test]
    fn test_lsp_to_mcp_position_both_max_does_not_overflow() {
        let (mcp_line, mcp_char) = mcp_at(u32::MAX, u32::MAX, None, PositionEncoding::Utf16).value;
        assert_eq!(mcp_line, u32::MAX);
        assert_eq!(mcp_char, u32::MAX);
    }

    #[test]
    fn test_offset_errors_are_typed() {
        let utf8 = PositionEncoding::Utf8;
        assert_eq!(
            units_at(utf8, "test", 100),
            Err(OffsetError::PastEnd {
                offset: 100,
                len: 4
            })
        );
        assert_eq!(
            units_at(utf8, "a\u{1F600}", 2),
            Err(OffsetError::InsideCharacter(2))
        );
        assert_eq!(
            byte_of(utf8, "a\u{1F600}", 2),
            Err(OffsetError::InsideCharacter(2))
        );
        let utf16 = PositionEncoding::Utf16;
        assert_eq!(
            byte_of(utf16, "a\u{1F600}", 9),
            Err(OffsetError::PastEnd { offset: 9, len: 3 })
        );
        let utf32 = PositionEncoding::Utf32;
        assert_eq!(
            byte_of(utf32, "a\u{1F600}", 3),
            Err(OffsetError::PastEnd { offset: 3, len: 2 })
        );
    }

    #[test]
    fn test_units_of_is_the_width_in_each_encoding() {
        for (ch, utf8, utf16, utf32) in [
            ('a', 1, 1, 1),
            ('\u{e9}', 2, 1, 1),
            ('\u{20ac}', 3, 1, 1),
            ('\u{1F600}', 4, 2, 1),
        ] {
            assert_eq!(PositionEncoding::Utf8.units_of(ch), utf8, "{ch}");
            assert_eq!(PositionEncoding::Utf16.units_of(ch), utf16, "{ch}");
            assert_eq!(PositionEncoding::Utf32.units_of(ch), utf32, "{ch}");
        }
    }

    #[test]
    fn test_floor_byte_in_rounds_a_column_inside_a_surrogate_pair_down() {
        let line = "a\u{1F600}b";
        let at = |column| Utf16Column::new(column).floor_byte_in(line);
        let inside = at(2);
        assert_eq!((inside.byte, inside.column), (1, Utf16Column::new(1)));
        let after = at(3);
        assert_eq!((after.byte, after.column), (5, Utf16Column::new(3)));
        let past = at(99);
        assert_eq!((past.byte, past.column), (6, Utf16Column::new(4)));
        let origin = at(0);
        assert_eq!((origin.byte, origin.column), (0, Utf16Column::new(0)));
    }

    #[test]
    fn test_ceil_byte_in_rounds_up_and_gives_up_past_the_byte_cap() {
        let line = "a\u{1F600}b";
        let start = ColumnBoundary {
            byte: 0,
            column: Utf16Column::new(0),
        };
        let ceil = |column, max| Utf16Column::new(column).ceil_byte_in(line, start, max);
        assert_eq!(ceil(2, 99), Some(5));
        assert_eq!(ceil(3, 99), Some(5));
        assert_eq!(ceil(99, 99), Some(6));
        assert_eq!(ceil(0, 99), Some(0));
        assert_eq!(ceil(4, 3), None);
        let mid = Utf16Column::new(1).floor_byte_in(line);
        assert_eq!(Utf16Column::new(2).ceil_byte_in(line, mid, 99), Some(5));
    }
}
