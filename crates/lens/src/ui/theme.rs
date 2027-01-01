//! Shared palette and layout helpers for Unicode-safe terminal rendering.

use ratatui::{
    Frame,
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::Clear,
};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub const NARROW_WIDTH: u16 = 76;

pub const BASE: Color = Color::Rgb(0x1a, 0x1b, 0x26);
pub const PANEL: Color = Color::Rgb(0x1f, 0x23, 0x35);
pub const BAR: Color = Color::Rgb(0x24, 0x28, 0x3b);
pub const ACTIVE_ROW: Color = Color::Rgb(42, 47, 68);
pub const NAVIGATOR_ROW: Color = Color::Rgb(53, 62, 89);
pub const SELECTED_ROW_TEXT: Color = Color::Rgb(242, 245, 255);
pub const MUTED: Color = Color::Rgb(0x56, 0x5f, 0x89);
pub const TEXT: Color = Color::Rgb(0xc0, 0xca, 0xf5);
pub const BLUE: Color = Color::Rgb(0x7a, 0xa2, 0xf7);
pub const TEXT_SELECTION_BACKGROUND: Color = Color::Rgb(0x2d, 0x3f, 0x76);
pub const TEXT_SELECTION: Style = Style::new()
    .bg(TEXT_SELECTION_BACKGROUND)
    .remove_modifier(Modifier::REVERSED);
pub const CYAN: Color = Color::Rgb(0x7d, 0xcf, 0xff);
pub const GREEN: Color = Color::Rgb(0x9e, 0xce, 0x6a);
pub const AMBER: Color = Color::Rgb(0xe0, 0xaf, 0x68);
pub const RED: Color = Color::Rgb(0xf7, 0x76, 0x8e);

pub fn list_selection(focused: bool) -> Style {
    Style::new().bg(if focused { NAVIGATOR_ROW } else { ACTIVE_ROW })
}

pub fn paint(frame: &mut Frame, area: Rect, background: Color) {
    let area = area.intersection(*frame.buffer_mut().area());
    if area.is_empty() {
        return;
    }
    // A CJK character or emoji can straddle either overlay edge. Clear outside
    // cells covered by that glyph before replacing the cells inside the rectangle.
    clear_crossing_glyphs(frame.buffer_mut(), area);
    frame.render_widget(Clear, area);
    frame
        .buffer_mut()
        .set_style(area, Style::new().fg(TEXT).bg(background));
}

fn clear_crossing_glyphs(buffer: &mut Buffer, area: Rect) {
    let bounds = *buffer.area();
    if area.left() == bounds.left() && area.right() == bounds.right() {
        return;
    }
    for y in area.top()..area.bottom() {
        // Walk glyph starts so this also finds a head several columns before an edge.
        let mut x = bounds.left();
        while x < area.right() {
            let end = x
                .saturating_add((buffer[(x, y)].symbol().width() as u16).max(1))
                .min(bounds.right());
            if end > area.left() {
                for col in (x..area.left()).chain(area.right()..end) {
                    let cell = &mut buffer[(col, y)];
                    let style = cell.style();
                    cell.reset();
                    cell.set_style(style);
                }
            }
            x = end;
        }
    }
}

pub fn elide_left(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut used = 1;
    let mut start = text.len();
    for (index, glyph) in text.grapheme_indices(true).rev() {
        used += glyph.width();
        if used > width {
            break;
        }
        start = index;
    }
    format!("…{}", &text[start..])
}

pub fn wrap_text(text: &str, width: usize, max_lines: usize) -> Vec<String> {
    if width == 0 || max_lines == 0 {
        return Vec::new();
    }
    let mut lines = vec![String::new()];
    let mut used = 0;
    for glyph in text.graphemes(true) {
        let (glyph, size) = if glyph.width() > width {
            ("�", 1)
        } else {
            (glyph, glyph.width())
        };
        if used + size > width {
            if lines.len() == max_lines {
                let line = lines.last_mut().unwrap();
                if used == width
                    && let Some((last, _)) = line.grapheme_indices(true).next_back()
                {
                    line.truncate(last);
                }
                line.push('…');
                break;
            }
            lines.push(String::new());
            used = 0;
        }
        lines.last_mut().unwrap().push_str(glyph);
        used += size;
    }
    lines
}
