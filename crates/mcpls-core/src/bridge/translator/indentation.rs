//! Indentation options of the formatting requests: what the caller asked for
//! and what is sent to the language server.

use super::dto::TabSize;

/// How a formatting request indents: with spaces or with tabs.
///
/// # Examples
///
/// ```
/// use mcpls_core::bridge::IndentStyle;
///
/// assert_ne!(IndentStyle::Spaces, IndentStyle::Tabs);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndentStyle {
    /// Indent with spaces.
    Spaces,
    /// Indent with tabs.
    Tabs,
}

/// The indentation options a caller gave to a formatting request; an omitted
/// field is inferred from the file, else it is 4 spaces.
///
/// # Examples
///
/// ```
/// use mcpls_core::bridge::{IndentationRequest, TabSize};
///
/// let request = IndentationRequest {
///     tab_size: Some(TabSize::try_from(2)?),
///     ..IndentationRequest::default()
/// };
/// assert_eq!(request.style, None);
/// # Ok::<(), mcpls_core::bridge::InvalidTabSize>(())
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IndentationRequest {
    /// Tab size the caller asked for.
    pub tab_size: Option<TabSize>,
    /// Whether the caller asked for spaces or for tabs.
    pub style: Option<IndentStyle>,
}

/// The indentation options sent to the language server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Indentation {
    pub(super) tab_size: TabSize,
    pub(super) style: IndentStyle,
}

impl Default for Indentation {
    fn default() -> Self {
        Self {
            tab_size: TabSize::default(),
            style: IndentStyle::Spaces,
        }
    }
}

/// Most lines of a document that indentation is inferred from.
pub(super) const INFERENCE_MAX_LINES: usize = 500;

/// Most bytes of a document that indentation is inferred from.
const INFERENCE_MAX_BYTES: usize = 64 * 1024;

/// Indent widths a space-indented file is recognised by, narrowest first.
const SPACE_STEPS: [u32; 4] = [2, 3, 4, 8];

/// The indentation style of `text`, or `None` when it shows none.
///
/// Mostly tab-indented lines mean tabs. Otherwise the most common increase of
/// the space indent between consecutive lines is the indent width; lines with
/// a single space (a comment continuation) are ignored.
pub(super) fn infer_indentation(text: &str) -> Option<Indentation> {
    let (text, _) = text.split_at(text.floor_char_boundary(INFERENCE_MAX_BYTES));
    let mut tab_lines = 0usize;
    let mut space_lines = 0usize;
    let mut steps = SPACE_STEPS.map(|width| (width, 0usize));
    let mut previous = 0usize;
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        if line.starts_with('\t') {
            tab_lines = tab_lines.saturating_add(1);
            continue;
        }
        let width = line
            .len()
            .saturating_sub(line.trim_start_matches(' ').len());
        if width == 1 {
            continue;
        }
        if width > 0 {
            space_lines = space_lines.saturating_add(1);
        }
        let increase = width.saturating_sub(previous);
        previous = width;
        if let Some((_, count)) = steps
            .iter_mut()
            .find(|(step, _)| usize::try_from(*step).is_ok_and(|step| step == increase))
        {
            *count = count.saturating_add(1);
        }
    }

    if tab_lines > space_lines {
        return Some(Indentation {
            style: IndentStyle::Tabs,
            ..Indentation::default()
        });
    }
    let (width, count) = steps.into_iter().rev().max_by_key(|&(_, count)| count)?;
    let tab_size = TabSize::try_from(width).ok()?;
    (count > 0).then_some(Indentation {
        tab_size,
        style: IndentStyle::Spaces,
    })
}

impl IndentationRequest {
    /// Whether a field is left for inference.
    pub(super) const fn is_partial(self) -> bool {
        self.tab_size.is_none() || self.style.is_none()
    }

    /// Fills each omitted field from `fallback`.
    pub(super) fn resolve(self, fallback: Indentation) -> Indentation {
        Indentation {
            tab_size: self.tab_size.unwrap_or(fallback.tab_size),
            style: self.style.unwrap_or(fallback.style),
        }
    }
}

impl From<Indentation> for lsp_types::FormattingOptions {
    fn from(indentation: Indentation) -> Self {
        Self {
            tab_size: indentation.tab_size.get(),
            insert_spaces: indentation.style == IndentStyle::Spaces,
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inferred(text: &str) -> Option<(u32, IndentStyle)> {
        infer_indentation(text).map(|found| (found.tab_size.get(), found.style))
    }

    #[test]
    fn two_space_and_four_space_files_are_recognised() {
        assert_eq!(
            inferred("a {\n  b {\n    c\n  }\n}\n"),
            Some((2, IndentStyle::Spaces))
        );
        assert_eq!(
            inferred("a:\n    b:\n        c\n"),
            Some((4, IndentStyle::Spaces))
        );
    }

    #[test]
    fn mostly_tab_indented_files_use_tabs() {
        assert_eq!(
            inferred("a {\n\tb\n\t\tc\n  d\n}\n"),
            Some((4, IndentStyle::Tabs))
        );
    }

    #[test]
    fn the_most_common_step_wins_in_mixed_files() {
        let text = "a\n    b\nc\n  d\ne\n  f\n";

        assert_eq!(inferred(text), Some((2, IndentStyle::Spaces)));
    }

    #[test]
    fn comment_continuation_lines_do_not_set_the_width() {
        let text = "/**\n * a\n * b\n */\nfn f() {\n    g();\n}\n";

        assert_eq!(inferred(text), Some((4, IndentStyle::Spaces)));
    }

    #[test]
    fn files_without_indentation_show_none() {
        assert_eq!(inferred(""), None);
        assert_eq!(inferred("a\nb\n\n"), None);
        assert_eq!(inferred(" * a\n * b\n"), None);
    }

    #[test]
    fn only_the_first_64_kib_are_read() {
        let text = format!("{}\n\ta\n\tb\n", "x".repeat(INFERENCE_MAX_BYTES));

        assert_eq!(inferred(&text), None);
    }

    #[test]
    fn an_explicit_field_wins_and_a_missing_one_takes_the_fallback() {
        let request = IndentationRequest {
            tab_size: None,
            style: Some(IndentStyle::Tabs),
        };

        let resolved = request.resolve(Indentation::default());

        assert_eq!(resolved.tab_size, TabSize::default());
        assert_eq!(resolved.style, IndentStyle::Tabs);
    }
}
