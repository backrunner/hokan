use std::{fmt, ops::Range};

use unicode_segmentation::GraphemeCursor;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EditError {
    OutOfBounds,
    NotUtf8Boundary,
    NotGraphemeBoundary,
}

impl fmt::Display for EditError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfBounds => formatter.write_str("edit range is outside the buffer"),
            Self::NotUtf8Boundary => formatter.write_str("edit range splits a UTF-8 code point"),
            Self::NotGraphemeBoundary => formatter.write_str("edit range splits a grapheme"),
        }
    }
}

pub fn apply_edit(text: &str, range: Range<usize>, replacement: &str) -> Result<String, EditError> {
    validate_edit_range(text, &range)?;
    let mut output =
        String::with_capacity(text.len() - (range.end - range.start) + replacement.len());
    output.push_str(&text[..range.start]);
    output.push_str(replacement);
    output.push_str(&text[range.end..]);
    Ok(output)
}

pub(crate) fn validate_edit_range(text: &str, range: &Range<usize>) -> Result<(), EditError> {
    if range.start > range.end || range.end > text.len() {
        return Err(EditError::OutOfBounds);
    }
    if !text.is_char_boundary(range.start) || !text.is_char_boundary(range.end) {
        return Err(EditError::NotUtf8Boundary);
    }
    let is_boundary = |offset| {
        offset == 0
            || offset == text.len()
            || GraphemeCursor::new(offset, text.len(), true).is_boundary(text, 0) == Ok(true)
    };
    if !is_boundary(range.start) || !is_boundary(range.end) {
        return Err(EditError::NotGraphemeBoundary);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_endpoints_agree_with_full_grapheme_segmentation() {
        use unicode_segmentation::UnicodeSegmentation;
        for text in ["", "ab\r\nc", "x🇸🇬🇨🇳y", "👩🏽‍💻 e\u{301} 文", "क्षत्र"]
        {
            let boundaries: Vec<_> = text
                .grapheme_indices(true)
                .map(|(offset, _)| offset)
                .chain(std::iter::once(text.len()))
                .collect();
            for offset in 0..=text.len() {
                assert_eq!(
                    validate_edit_range(text, &(offset..offset)).is_ok(),
                    boundaries.contains(&offset),
                    "{text:?} at {offset}"
                );
            }
        }
    }

    #[test]
    fn never_splits_combining_graphemes() {
        let text = "a\u{301}b";
        assert_eq!(
            apply_edit(text, 0..3, "x").expect("whole grapheme can be replaced"),
            "xb"
        );
        assert_eq!(
            apply_edit(text, 1..3, "x"),
            Err(EditError::NotGraphemeBoundary)
        );
    }
}
