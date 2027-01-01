//! Rimuru's pane inspection interface, adapted from Herdr Lens.

mod browser;
mod context;
mod file;
mod git;
pub mod help;
mod refs;
mod snapshot;
mod ui;

use std::{
    io,
    ops::Range,
    path::{Path, PathBuf},
};

use ratatui::{Frame, layout::Rect, style::Color};
use rimuru_protocol::PaneInspection;

pub use refs::{FileLocation, Target};
pub use ui::theme::{ACTIVE_ROW, NAVIGATOR_ROW, SELECTED_ROW_TEXT, TEXT_SELECTION};

pub const FILE_TREE_KEY: crossterm::event::KeyCode = crossterm::event::KeyCode::F(6);
pub const GIT_LIST_KEY: crossterm::event::KeyCode = crossterm::event::KeyCode::F(7);

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub enum Effect {
    None,
    Draft { text: String, close: bool },
    CopyPath(PathBuf),
    CopyText(String),
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Copy,
    Git,
    Files,
}

pub struct Lens(ui::App);

pub struct ReferenceSpan {
    pub row: u16,
    pub columns: Range<u16>,
    pub target: Target,
    pub occurrence: usize,
}

pub fn references(inspection: &PaneInspection) -> Vec<ReferenceSpan> {
    let snapshot = snapshot::Snapshot::from_frame(&inspection.frame, &inspection.links);
    refs::extract(
        &snapshot,
        &inspection.wrapped_rows,
        (&inspection.wrapped_prefix, &inspection.wrapped_suffix),
    )
    .into_iter()
    .map(|reference| ReferenceSpan {
        row: reference.y,
        columns: reference.columns,
        target: reference.target,
        occurrence: reference.occurrence,
    })
    .collect()
}

pub fn resolve_tool_path(cwd: &Path, path: &Path) -> io::Result<PathBuf> {
    context::SessionContext {
        cwd: Some(cwd.into()),
        ..Default::default()
    }
    .with_git()
    .resolve_reference(path)
    .map(|(path, _)| path)
}

pub fn open_copy_url(url: &str) -> String {
    browser::open(url)
}

impl Lens {
    pub fn tab(&self) -> Tab {
        self.0.tab()
    }

    pub fn select_tab(&mut self, tab: Tab) {
        self.0.switch_tab(tab);
    }

    pub fn new(cwd: PathBuf) -> Self {
        Self(ui::App::new(
            context::SessionContext {
                cwd: Some(cwd),
                ..Default::default()
            }
            .with_git(),
        ))
    }

    pub fn open_reference_path(&mut self, path: &Path, location: FileLocation) -> io::Result<()> {
        self.0.open_reference_path(path, location)
    }

    pub fn event(&mut self, event: crossterm::event::Event) -> Effect {
        self.0.event(event)
    }

    pub fn set_review_enabled(&mut self, enabled: bool) {
        self.0.set_review_enabled(enabled);
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        statusbar_background: Color,
        focused: bool,
    ) -> Option<Rect> {
        self.0.draw(frame, area, statusbar_background, focused)
    }

    pub fn draw_help(&mut self, frame: &mut Frame<'_>, style: help::HelpStyle) {
        self.0.draw_help(frame, style);
    }

    pub fn help_area(&self, bounds: Rect) -> Option<Rect> {
        self.0.help_area(bounds)
    }

    pub fn draw_image_cells(&self, frame: &mut Frame<'_>, area: Rect) {
        if let Some(picture) = self.0.picture() {
            picture.draw_cells(frame, area);
        }
    }

    pub fn set_status(&mut self, message: String) {
        self.0.set_status(message);
    }
}

pub struct Graphics(ui::KittyOutput<io::Stdout>);

impl Graphics {
    pub fn new() -> Self {
        Self(ui::KittyOutput::new(io::stdout()))
    }

    pub fn show(&mut self, lens: &Lens, area: Option<Rect>) -> io::Result<()> {
        self.0
            .show(area.and_then(|rect| lens.0.picture().map(|picture| (picture, rect))))
    }

    pub fn clear(&mut self) -> io::Result<()> {
        self.0.clear()
    }

    pub fn resize(&mut self) -> io::Result<()> {
        self.0.resize()
    }
}

impl Default for Graphics {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend, widgets::Paragraph};

    #[test]
    fn inspection_tools_stay_inside_the_reserved_area() {
        let directory = tempfile::tempdir().unwrap();
        let mut lens = Lens::new(directory.path().to_owned());
        lens.select_tab(Tab::Files);
        let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
        let pane = Rect::new(20, 1, 47, 23);
        for keys in ["", "?", "q", "/"] {
            for key in keys.chars() {
                lens.event(Event::Key(KeyEvent::new(
                    KeyCode::Char(key),
                    KeyModifiers::NONE,
                )));
            }
            term.draw(|frame| {
                frame.render_widget(Paragraph::new("Sidebar"), Rect::new(0, 10, 10, 1));
                frame.render_widget(Paragraph::new("Sibling"), Rect::new(68, 10, 15, 1));
                lens.draw(frame, pane, Color::Reset, true);
            })
            .unwrap();
            let buffer = term.backend().buffer();
            assert_eq!(buffer[(0, 10)].symbol(), "S");
            assert_eq!(buffer[(68, 10)].symbol(), "S");
        }
    }
}
