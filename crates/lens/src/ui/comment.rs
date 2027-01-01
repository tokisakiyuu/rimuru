//! Inline review editor and transfer of review drafts to the source agent pane.

use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::Stylize;
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::Style,
    text::Line,
    widgets::{Block, BorderType, Padding, Paragraph, Wrap},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::refs::FileLocation;

use super::{display_text, theme};

pub(super) struct Comment {
    label: String,
    input: String,
    cursor: usize,
    error: Option<String>,
}

pub(super) enum Outcome {
    Editing,
    Cancelled,
    Saved(String),
}

impl Comment {
    pub fn new(
        path: &Path,
        base: Option<&Path>,
        range: Option<(usize, usize)>,
        previous: &str,
    ) -> Self {
        let input = one_line(previous);
        let cursor = input.len();
        Self {
            label: reference_label(path, base, range),
            input,
            cursor,
            error: None,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Outcome {
        if key.kind == KeyEventKind::Release {
            return Outcome::Editing;
        }
        match key.code {
            KeyCode::Esc if key.kind == KeyEventKind::Press => return Outcome::Cancelled,
            KeyCode::Enter if key.kind == KeyEventKind::Press => {
                let text = one_line(&self.input);
                let text = text.trim();
                if !text.is_empty() {
                    return Outcome::Saved(text.to_owned());
                }
                self.error = Some("Enter a comment first.".into());
            }
            KeyCode::Backspace => {
                let previous = self.previous_boundary();
                if previous < self.cursor {
                    self.input.drain(previous..self.cursor);
                    self.cursor = previous;
                    self.error = None;
                }
            }
            KeyCode::Left => self.cursor = self.previous_boundary(),
            KeyCode::Right => {
                self.cursor = self
                    .input
                    .grapheme_indices(true)
                    .find(|&(index, _)| index > self.cursor)
                    .map_or(self.input.len(), |(index, _)| index);
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.input.len(),
            KeyCode::Char(ch)
                if !ch.is_control()
                    && !key.modifiers.intersects(
                        KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                    ) =>
            {
                self.input.insert(self.cursor, ch);
                self.cursor += ch.len_utf8();
                self.error = None;
            }
            _ => {}
        }
        Outcome::Editing
    }

    fn previous_boundary(&self) -> usize {
        self.input
            .grapheme_indices(true)
            .rfind(|&(index, _)| index < self.cursor)
            .map_or(0, |(index, _)| index)
    }

    pub fn draw(&self, frame: &mut Frame, area: Rect, focused: bool) {
        if area.is_empty() {
            return;
        }
        if area.width < 5 || area.height < 3 {
            self.draw_input(frame, Rect::new(area.x, area.y, area.width, 1), focused);
            return;
        }
        theme::paint(frame, area, theme::PANEL);
        let mut border = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(theme::CYAN))
            .title(Line::styled(
                format!(" Comment · {} ", self.label),
                Style::new().fg(theme::CYAN).bold(),
            ))
            .padding(Padding::horizontal(1));
        if area.height == 3
            && let Some(error) = &self.error
        {
            border = border.title_bottom(Line::styled(
                format!(" {} ", display_text(error)),
                Style::new().fg(theme::RED),
            ));
        }
        let inner = border.inner(area);
        frame.render_widget(border, area);

        let input = Rect::new(inner.x, inner.y, inner.width, 1);
        self.draw_input(frame, input, focused);

        if inner.height > 1 {
            let (message, color) = match &self.error {
                Some(error) => (display_text(error), theme::RED),
                None => ("Enter save · Esc cancel".into(), theme::BLUE),
            };
            let status = Rect::new(inner.x, inner.y + 1, inner.width, inner.height - 1);
            frame.render_widget(
                Paragraph::new(message)
                    .style(Style::new().fg(color))
                    .wrap(Wrap { trim: true }),
                status,
            );
        }
    }

    fn draw_input(&self, frame: &mut Frame, input: Rect, focused: bool) {
        if input.is_empty() {
            return;
        }
        theme::paint(frame, input, theme::BAR);
        let column = self.input[..self.cursor].width();
        let hidden = column.saturating_sub(usize::from(input.width - 1));
        let mut offset = 0;
        let mut start = 0;
        for (index, grapheme) in self.input[..self.cursor].grapheme_indices(true) {
            if offset >= hidden {
                break;
            }
            offset += grapheme.width();
            start = index + grapheme.len();
        }
        frame.render_widget(Line::raw(&self.input[start..]), input);
        let visible_column = self.input[start..self.cursor]
            .width()
            .min(usize::from(input.width - 1));
        if focused {
            frame.set_cursor_position(Position::new(input.x + visible_column as u16, input.y));
        }
    }
}

pub(super) fn draw_file_comment(frame: &mut Frame, area: Rect, label: &str, text: &str) -> Rect {
    if area.width < 5 || area.height < 4 {
        return area;
    }
    let width = usize::from(area.width - 4);
    let max_lines = usize::from((area.height / 2).max(3) - 2);
    let mut lines = super::preview::wrap_comment(text, width);
    let clipped = lines.len() > max_lines;
    lines.truncate(max_lines);
    if clipped {
        lines[max_lines - 1] = "…".into();
    }
    let height = lines.len() as u16 + 2;
    let card = Rect { height, ..area };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(theme::BLUE))
        .title(Line::styled(
            format!(" Comment queued · {label} "),
            Style::new().fg(theme::BLUE).bold(),
        ))
        .padding(Padding::horizontal(1));
    theme::paint(frame, card, theme::PANEL);
    frame.render_widget(
        Paragraph::new(lines.into_iter().map(Line::raw).collect::<Vec<_>>()).block(block),
        card,
    );
    Rect::new(area.x, area.y + height, area.width, area.height - height)
}

fn one_line(text: &str) -> String {
    display_text(text).replace(['\u{2028}', '\u{2029}'], " ")
}

pub(super) fn reference_label(
    path: &Path,
    base: Option<&Path>,
    range: Option<(usize, usize)>,
) -> String {
    let path = base
        .and_then(|base| path.strip_prefix(base).ok())
        .unwrap_or(path);
    let location = range.map_or_else(String::new, |(start, end)| {
        FileLocation {
            row: Some(start),
            end_row: Some(end),
            col: None,
        }
        .to_string()
    });
    format!("[{}{location}]", one_line(&path.to_string_lossy()))
}

pub(super) fn format_review_item(
    path: &Path,
    base: Option<&Path>,
    range: Option<(usize, usize)>,
    comment: Option<&str>,
) -> String {
    let label = reference_label(path, base, range);
    match comment {
        Some(comment) => format!("{label}\n{}", one_line(comment).trim()),
        None => label,
    }
}
