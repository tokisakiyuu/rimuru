//! Grapheme-based movement and display-cell coordinates for text views.

use std::{borrow::Cow, ops::Range};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(super) fn word_target<'a>(
    motion: char,
    current: usize,
    column: usize,
    rows: usize,
    line_at: impl Fn(usize) -> Cow<'a, str>,
) -> (usize, usize) {
    let big_word = motion.is_ascii_uppercase();
    let forward = !motion.eq_ignore_ascii_case(&'b');
    let word_end = motion.eq_ignore_ascii_case(&'e');
    let mut row = current;
    loop {
        let line = line_at(row);
        let classes: Vec<_> = line
            .graphemes(true)
            .map(|glyph| word_class(glyph, big_word))
            .collect();
        let boundary = |column: usize| {
            let class = classes[column];
            let neighbor = if word_end {
                classes.get(column + 1)
            } else {
                column
                    .checked_sub(1)
                    .and_then(|previous| classes.get(previous))
            };
            class != 0 && neighbor != Some(&class)
        };
        let found = if forward {
            ((if row == current { column + 1 } else { 0 })..classes.len())
                .find(|&col| boundary(col))
        } else {
            (0..if row == current {
                column
            } else {
                classes.len()
            })
                .rev()
                .find(|&col| boundary(col))
        };
        if let Some(column) = found.or_else(|| (classes.is_empty() && row != current).then_some(0))
        {
            return (row, column);
        }
        if forward && row + 1 < rows {
            row += 1;
        } else if !forward && row > 0 {
            row -= 1;
        } else {
            let column = if forward {
                classes.len().saturating_sub(1)
            } else {
                0
            };
            return (row, column);
        }
    }
}

pub(super) fn glyph_width(glyph: &str) -> usize {
    if glyph == "	" {
        4
    } else {
        glyph.width().max(1)
    }
}

pub(super) fn block_row(line: &str, cells: &Range<usize>) -> String {
    let mut text = String::new();
    let mut start = 0;
    for glyph in line.graphemes(true) {
        let end = start + glyph_width(glyph);
        let overlap = end.min(cells.end).saturating_sub(start.max(cells.start));
        if overlap > 0 {
            if overlap == end - start && !matches!(glyph, "\t" | "\r") {
                text.push_str(glyph);
            } else {
                text.extend(std::iter::repeat_n(' ', overlap));
            }
        }
        if end >= cells.end {
            break;
        }
        start = end;
    }
    text
}

pub(super) fn grapheme_cells(line: &str, column: usize) -> Range<usize> {
    let mut start = 0;
    for (index, glyph) in line.graphemes(true).enumerate() {
        let end = start + glyph_width(glyph);
        if index == column {
            return start..end;
        }
        start = end;
    }
    start..start + 1
}

pub(super) fn column_at_cell(line: &str, cell: usize) -> usize {
    let mut end = 0;
    let mut column = 0;
    for (index, glyph) in line.graphemes(true).enumerate() {
        column = index;
        end += glyph_width(glyph);
        if cell < end {
            break;
        }
    }
    column
}

fn word_class(glyph: &str, big_word: bool) -> u8 {
    if glyph.chars().all(char::is_whitespace) {
        0
    } else if big_word || glyph.starts_with(|ch: char| ch.is_alphanumeric() || ch == '_') {
        1
    } else {
        2
    }
}
