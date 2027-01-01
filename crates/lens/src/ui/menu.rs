//! Context-sensitive shortcut descriptions and hit targets for the floating menu.

use std::borrow::Cow;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::Style,
    text::{Line, Span},
};

use crate::help::{self, HelpStyle};

use super::theme;

pub(super) enum Context {
    GitList {
        selected: bool,
        section: bool,
        history: bool,
    },
    GitDetail {
        patch: bool,
        hunks: bool,
        matches: bool,
        visual: bool,
    },
    FilesTree {
        selected: bool,
        directory: bool,
        file: bool,
    },
    FilesPreview {
        text: bool,
        markdown: bool,
        file: bool,
        selections: usize,
        visual: bool,
        searching: bool,
        matches: bool,
    },
}

type Binding = (&'static str, KeyCode);

pub(super) struct Row {
    keys: Vec<Binding>,
    label: Cow<'static, str>,
    modifiers: KeyModifiers,
}

impl Row {
    fn new(keys: &[Binding], label: impl Into<Cow<'static, str>>) -> Self {
        Self {
            keys: keys.to_vec(),
            label: label.into(),
            modifiers: KeyModifiers::NONE,
        }
    }
}

impl Context {
    pub(super) fn rows(&self, review_enabled: bool) -> Vec<Row> {
        use KeyCode::{Backspace, Char, Enter, Esc};
        let mut rows = Vec::new();
        let mut add = |keys: &[Binding], label| rows.push(Row::new(keys, label));
        match *self {
            Self::GitList {
                selected,
                section,
                history,
            } => {
                if section {
                    add(&[("j", Char('j')), ("k", Char('k'))], "Next / previous row");
                    add(
                        &[("gg", KeyCode::Home), ("G", Char('G'))],
                        "First / last row",
                    );
                    add(&[("h", Char('h')), ("l", Char('l'))], "Collapse / expand");
                }
                if history {
                    add(
                        &[("[", Char('[')), ("]", Char(']'))],
                        "Older / newer commit",
                    );
                }
                if selected {
                    add(&[("Enter", Enter), ("e", Char('e'))], "Open diff");
                    add(&[("o", Char('o'))], "Open in Files");
                    add(&[("y", Char('y'))], "Copy relative path");
                    add(&[("Y", Char('Y'))], "Copy absolute path");
                }
            }
            Self::GitDetail {
                patch,
                hunks,
                matches,
                visual,
            } => {
                if patch {
                    add(&[("/", Char('/'))], "Search");
                    if matches {
                        add(&[("n", Char('n')), ("N", Char('N'))], "Next / prev match");
                    }
                    add(
                        &[("j", Char('j')), ("k", Char('k'))],
                        "Next / previous line",
                    );
                    add(
                        &[("h", Char('h')), ("l", Char('l'))],
                        "Previous / next character",
                    );
                    add(
                        &[("w", Char('w')), ("b", Char('b')), ("e", Char('e'))],
                        "Word motions",
                    );
                    add(
                        &[("0", Char('0')), ("^", Char('^')), ("$", Char('$'))],
                        "Start / first text / end of line",
                    );
                    add(
                        &[("gg", KeyCode::Home), ("G", Char('G'))],
                        "First / last line",
                    );
                    add(
                        &[("v", Char('v')), ("V", Char('V'))],
                        "Select characters / lines",
                    );
                    if hunks {
                        add(
                            &[("[", Char('[')), ("]", Char(']'))],
                            "Previous / next hunk",
                        );
                    }
                    add(&[("Enter", Enter), ("o", Char('o'))], "Open line in Files");
                } else {
                    add(&[("o", Char('o'))], "Open in Files");
                }
                add(
                    &[
                        ("F7", crate::GIT_LIST_KEY),
                        ("-", Char('-')),
                        ("Backspace", Backspace),
                    ],
                    "Back to changes",
                );
                add(
                    &[("y", Char('y'))],
                    if visual {
                        "Copy selection"
                    } else {
                        "Copy relative path"
                    },
                );
                add(&[("Y", Char('Y'))], "Copy absolute path");
                if visual {
                    add(&[("Esc", Esc)], "Cancel selection");
                }
            }
            Self::FilesTree {
                selected,
                directory,
                file,
            } => {
                if selected {
                    add(
                        &[("j", Char('j')), ("k", Char('k'))],
                        "Next / previous entry",
                    );
                    add(
                        &[("gg", KeyCode::Home), ("G", Char('G'))],
                        "First / last entry",
                    );
                    add(
                        &[("Enter", Enter)],
                        if directory {
                            "Open directory"
                        } else {
                            "Open preview"
                        },
                    );
                    if directory {
                        add(&[("l", Char('l'))], "Open directory");
                    }
                    add(&[("h", Char('h'))], "Parent directory");
                }
                add(&[("/", Char('/')), ("f", Char('f'))], "Filter directory");
                add(&[(".", Char('.'))], "Toggle hidden / ignored");
                if file && review_enabled {
                    add(&[("a", Char('a'))], "Toggle file citation");
                    add(&[("c", Char('c'))], "Comment on file");
                }
                if file {
                    add(&[("e", Char('e'))], "Open preview");
                }
                if selected {
                    add(&[("y", Char('y'))], "Copy relative path");
                    add(&[("Y", Char('Y'))], "Copy absolute path");
                }
            }
            Self::FilesPreview {
                text,
                markdown,
                file,
                selections,
                visual,
                searching,
                matches,
            } => {
                add(
                    &[
                        ("F6", crate::FILE_TREE_KEY),
                        ("-", Char('-')),
                        ("Backspace", Backspace),
                    ],
                    "Back to file tree",
                );
                if !text {
                    add(&[("f", Char('f'))], "Find files");
                }
                if markdown {
                    add(&[("m", Char('m'))], "Source / Rendered");
                }
                if text {
                    add(&[("/", Char('/'))], "Search");
                    if matches {
                        add(&[("n", Char('n')), ("N", Char('N'))], "Next / prev match");
                    }
                    add(
                        &[("j", Char('j')), ("k", Char('k'))],
                        "Next / previous line",
                    );
                    add(&[("h", Char('h')), ("l", Char('l'))], "Move by character");
                    add(
                        &[("w", Char('w')), ("b", Char('b')), ("e", Char('e'))],
                        "Word motions",
                    );
                    add(
                        &[("0", Char('0')), ("^", Char('^')), ("$", Char('$'))],
                        "Start / first nonblank / end",
                    );
                    add(&[("G", Char('G'))], "Last line (gg for first)");
                    add(
                        &[("f", Char('f')), ("t", Char('t'))],
                        "Find character on line",
                    );
                    add(
                        &[("v", Char('v')), ("V", Char('V'))],
                        if visual {
                            "Lock selection"
                        } else {
                            "Select characters / lines"
                        },
                    );
                    if selections > 0 {
                        add(&[("x", Char('x')), ("d", Char('d'))], "Remove selection");
                    }
                    if selections > 0 || visual {
                        add(&[("X", Char('X'))], "Clear selections");
                    }
                    if searching {
                        add(&[("Esc", Esc)], "Clear search");
                    } else if visual {
                        add(&[("Esc", Esc)], "Cancel visual mode");
                    } else if selections > 0 {
                        add(&[("Esc", Esc)], "Clear line selections");
                    }
                    if selections > 1 {
                        add(&[("[", Char('[')), ("]", Char(']'))], "Jump selection");
                    }
                }
                if file && review_enabled {
                    if selections == 0 && !visual {
                        add(&[("a", Char('a'))], "Toggle file citation");
                    }
                    add(&[("c", Char('c'))], "Comment");
                }
                add(
                    &[("y", Char('y'))],
                    if visual {
                        "Copy selection"
                    } else {
                        "Copy relative path"
                    },
                );
                add(&[("Y", Char('Y'))], "Copy absolute path");
            }
        }
        if let Self::FilesPreview {
            text: true, visual, ..
        } = *self
        {
            let mut block = Row::new(
                &[("Ctrl+V", Char('v'))],
                if visual {
                    "Lock selection"
                } else {
                    "Select rectangular block"
                },
            );
            block.modifiers = KeyModifiers::CONTROL;
            rows.push(block);
        }
        if matches!(self, Self::GitDetail { patch: true, .. }) {
            let mut block = Row::new(&[("Ctrl+V", Char('v'))], "Select rectangular block");
            block.modifiers = KeyModifiers::CONTROL;
            rows.push(block);
        }
        if matches!(
            self,
            Self::FilesTree { selected: true, .. }
                | Self::GitList { section: true, .. }
                | Self::GitDetail { patch: true, .. }
        ) {
            let mut page = Row::new(
                &[("Ctrl+D", Char('d')), ("Ctrl+U", Char('u'))],
                "Half page down / up",
            );
            page.modifiers = KeyModifiers::CONTROL;
            rows.push(page);
        }
        if review_enabled && matches!(self, Self::FilesPreview { file: true, .. }) {
            rows.push(Row::new(&[("s", Char('s'))], "Send review"));
            rows.push(Row::new(&[("S", Char('S'))], "Send review & close"));
        }
        rows.push(Row::new(&[("r", Char('r'))], "Refresh"));
        rows.push(Row::new(&[("q", Char('q'))], "Quit"));
        rows
    }
}

#[derive(Default)]
pub(super) struct Menu {
    pub area: Rect,
    hits: Vec<(Rect, KeyEvent)>,
    offset: usize,
    max_offset: usize,
}

impl Menu {
    pub fn key_at(&self, at: Position) -> Option<KeyEvent> {
        self.hits
            .iter()
            .find_map(|(hit, key)| hit.contains(at).then_some(*key))
    }

    pub fn scroll(&mut self, delta: isize) {
        self.offset = self
            .offset
            .saturating_add_signed(delta)
            .min(self.max_offset);
    }

    pub fn area_for(bounds: Rect, count: usize) -> Rect {
        help::area(
            bounds,
            count.saturating_add(3).min(usize::from(u16::MAX)) as u16,
        )
    }

    pub fn page(&self) -> isize {
        self.area.height.saturating_sub(3) as isize
    }

    pub fn draw(&mut self, frame: &mut Frame, bounds: Rect, rows: Vec<Row>, style: HelpStyle) {
        self.area = Self::area_for(bounds, rows.len());
        self.hits.clear();
        if self.area.is_empty() {
            return;
        }
        let block = style.block();
        let content = block.inner(self.area);
        theme::paint(frame, self.area, style.background);
        frame.render_widget(block, self.area);
        if content.is_empty() {
            return;
        }
        let page = self.page() as usize;
        self.max_offset = rows.len().saturating_sub(page);
        self.offset = self.offset.min(self.max_offset);
        let hint = if self.max_offset > 0 {
            " ↑↓ Scroll   Esc Close"
        } else {
            " Esc Close"
        };
        frame.render_widget(
            Line::styled(hint, Style::new().fg(style.accent)),
            Rect::new(content.x, content.bottom() - 1, content.width, 1),
        );

        for (row, binding) in rows.into_iter().skip(self.offset).take(page).enumerate() {
            let y = content.y + row as u16;
            let mut x = content.x + content.width.min(1);
            let mut spans = vec![Span::raw(" ")];
            for &(name, key) in &binding.keys {
                // All key labels are ASCII.
                let columns = (name.len() as u16 + 1).min(content.right() - x);
                self.hits.push((
                    Rect::new(x, y, columns, 1),
                    KeyEvent::new(key, binding.modifiers),
                ));
                x += columns;
                spans.push(Span::raw(format!("{name} ")));
            }
            if !binding.label.is_empty() {
                self.hits.push((
                    Rect::new(x, y, content.right() - x, 1),
                    KeyEvent::new(binding.keys[0].1, binding.modifiers),
                ));
                let padding = 19u16
                    .min(content.width / 2)
                    .saturating_sub(x - content.x)
                    .max(1);
                spans.push(Span::raw(" ".repeat(usize::from(padding))));
                spans.push(Span::raw(binding.label));
            }
            frame.render_widget(Line::from(spans), Rect::new(content.x, y, content.width, 1));
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend};

    use super::*;

    #[test]
    fn short_viewport_scrolls_to_clickable_global_keys() {
        let mut terminal = Terminal::new(TestBackend::new(24, 7)).unwrap();
        let mut menu = Menu::default();
        let draw = |frame: &mut Frame, menu: &mut Menu| {
            let rows = Context::FilesTree {
                selected: true,
                directory: false,
                file: true,
            }
            .rows(true);
            menu.draw(
                frame,
                frame.area(),
                rows,
                HelpStyle {
                    text: ratatui::style::Color::White,
                    background: ratatui::style::Color::Black,
                    border: ratatui::style::Color::Gray,
                    accent: ratatui::style::Color::Blue,
                },
            );
        };
        terminal.draw(|frame| draw(frame, &mut menu)).unwrap();
        assert_eq!(menu.area, Rect::new(1, 0, 22, 6));
        assert!(
            menu.hits
                .iter()
                .all(|(_, key)| key.code != KeyCode::Char('q'))
        );
        menu.scroll(100);
        terminal.draw(|frame| draw(frame, &mut menu)).unwrap();
        let bottom = menu.area.bottom();
        assert_eq!(
            menu.key_at(Position::new(3, bottom - 3)),
            Some(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE))
        );
        assert_eq!(
            menu.key_at(Position::new(3, bottom - 4)),
            Some(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE))
        );
        assert_eq!(
            menu.key_at(Position::new(3, bottom - 5)),
            Some(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL))
        );
    }
}
