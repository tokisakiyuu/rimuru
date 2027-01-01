//! Overlay event loop, shared keyboard and mouse routing, and view composition.

mod comment;
mod files;
mod git;
mod menu;
mod mouse;
mod preview;
mod search;
mod text_motion;
pub(crate) mod theme;

use std::{
    io,
    path::{Path, PathBuf},
};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Position, Rect},
    style::{Color, Style},
    text::Line,
};

use crate::{Effect, Tab, context::SessionContext, help::HelpStyle, refs::FileLocation};

pub(crate) use self::preview::KittyOutput;

use self::{files::Files, git::GitView, menu::Menu, preview::Picture};

pub struct App {
    context: SessionContext,
    tab: Tab,
    files: Option<Files>,
    git: Option<GitView>,
    status: Option<String>,
    review_enabled: bool,
    menu: Option<Menu>,
}

impl App {
    pub fn new(context: SessionContext) -> Self {
        Self {
            context,
            tab: Tab::Copy,
            files: None,
            git: None,
            status: None,
            review_enabled: false,
            menu: None,
        }
    }

    pub fn event(&mut self, event: Event) -> Effect {
        match event {
            Event::Key(key) => self.handle_key(key),
            Event::Mouse(mouse) => mouse::Action::from_event(mouse)
                .map_or(Effect::None, |(action, at)| self.handle_mouse(action, at)),
            _ => Effect::None,
        }
    }

    pub fn tab(&self) -> Tab {
        self.tab
    }

    fn help_rows(&self) -> Vec<menu::Row> {
        let context = match self.tab {
            Tab::Copy => return Vec::new(),
            Tab::Git => self.git.as_ref().unwrap().menu_context(),
            Tab::Files => self.files.as_ref().unwrap().menu_context(),
        };
        context.rows(self.review_enabled)
    }

    pub fn help_area(&self, bounds: Rect) -> Option<Rect> {
        self.menu.as_ref()?;
        Some(Menu::area_for(bounds, self.help_rows().len()))
    }

    pub fn set_status(&mut self, message: String) {
        self.status = Some(message);
    }

    pub fn set_review_enabled(&mut self, enabled: bool) {
        if self.review_enabled
            && !enabled
            && let Some(files) = &mut self.files
        {
            files.cancel_comment();
        }
        self.review_enabled = enabled;
    }

    fn handle_mouse(&mut self, action: mouse::Action, at: Position) -> Effect {
        use mouse::Action::{Click, Scroll};
        if let Some(menu) = &mut self.menu {
            match action {
                Click => {
                    if let Some(key) = menu.key_at(at) {
                        self.menu = None;
                        return self.handle_key(key);
                    }
                    if !menu.area.contains(at) {
                        self.menu = None;
                    }
                }
                Scroll(delta) if menu.area.contains(at) => menu.scroll(delta),
                _ => {}
            }
            return Effect::None;
        }
        if self.preview_search_editing() {
            return Effect::None;
        }
        match self.tab {
            Tab::Copy => {}
            Tab::Git => {
                if action == Click {
                    self.status = None;
                }
                let git = self.git.as_mut().unwrap();
                if git.mouse(action, at)
                    && let Some((path, location)) = git.file_to_open()
                {
                    self.open_file(path, location);
                }
            }
            Tab::Files => {
                let context = &self.context;
                let base = context
                    .git_root
                    .as_deref()
                    .or_else(|| context.working_dir());
                self.files
                    .as_mut()
                    .unwrap()
                    .mouse(action, at, base, self.review_enabled);
            }
        }
        Effect::None
    }

    fn preview_search_editing(&self) -> bool {
        match self.tab {
            Tab::Files => self
                .files
                .as_ref()
                .is_some_and(Files::editing_preview_search),
            Tab::Git => self.git.as_ref().is_some_and(GitView::editing_search),
            Tab::Copy => false,
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> Effect {
        if self.tab == Tab::Files && self.files.as_ref().is_some_and(Files::awaiting_find) {
            self.files.as_mut().unwrap().handle_key(key);
            return Effect::None;
        }
        if self.preview_search_editing() {
            self.status = None;
            match self.tab {
                Tab::Files => self.files.as_mut().unwrap().handle_key(key),
                Tab::Git => {
                    self.git.as_mut().unwrap().handle_key(key);
                }
                Tab::Copy => {}
            }
            return Effect::None;
        }
        if self.tab == Tab::Files && self.files.as_ref().is_some_and(Files::editing_search) {
            self.files.as_mut().unwrap().handle_key(key);
            return Effect::None;
        }
        let context = &self.context;
        let base = context
            .git_root
            .as_deref()
            .or_else(|| context.working_dir());
        if self.tab == Tab::Files && self.files.as_ref().is_some_and(Files::editing_comment) {
            self.files.as_mut().unwrap().handle_review_key(key, base);
            return Effect::None;
        }
        if key.kind == KeyEventKind::Release
            || key.code == KeyCode::Char(' ')
            || (key.code == KeyCode::Esc && key.kind != KeyEventKind::Press)
        {
            return Effect::None;
        }
        let key = match (key.code, key.modifiers) {
            (KeyCode::Char('n'), KeyModifiers::CONTROL) => {
                KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)
            }
            (KeyCode::Char('p'), KeyModifiers::CONTROL) => {
                KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)
            }
            _ => key,
        };
        if key.code == KeyCode::Char('q') && key.modifiers.is_empty() {
            if key.kind != KeyEventKind::Press {
                return Effect::None;
            }
            if self.menu.take().is_some() {
                return Effect::None;
            }
            return Effect::Close;
        }
        if key.code == KeyCode::Char('?') {
            if key.kind == KeyEventKind::Press {
                self.menu = self.menu.is_none().then(Menu::default);
            }
            return Effect::None;
        }
        if let Some(menu) = &mut self.menu {
            match key.code {
                KeyCode::Esc | KeyCode::Enter => {
                    self.menu = None;
                    return Effect::None;
                }
                KeyCode::Up | KeyCode::Char('k') => menu.scroll(-1),
                KeyCode::Down | KeyCode::Char('j') => menu.scroll(1),
                KeyCode::PageUp | KeyCode::Left | KeyCode::Char('h') => menu.scroll(-menu.page()),
                KeyCode::PageDown | KeyCode::Right | KeyCode::Char('l') => menu.scroll(menu.page()),
                KeyCode::Home => menu.scroll(isize::MIN),
                KeyCode::End => menu.scroll(isize::MAX),
                _ => {
                    self.menu = None;
                    return self.handle_key(key);
                }
            }
            return Effect::None;
        }
        if self.review_enabled && self.tab == Tab::Files && key.kind == KeyEventKind::Press {
            let close = match (key.code, key.modifiers) {
                (KeyCode::Char('s'), KeyModifiers::NONE) => Some(false),
                (KeyCode::Char('S'), KeyModifiers::NONE | KeyModifiers::SHIFT)
                | (KeyCode::Char('s'), KeyModifiers::SHIFT | KeyModifiers::CONTROL) => Some(true),
                _ => None,
            };
            if let Some(close) = close {
                let text = self.files.as_mut().unwrap().review_text(base);
                if text.is_empty() {
                    self.status = Some(
                        "Nothing to send. Select lines, press a to cite, or c to comment.".into(),
                    );
                    return Effect::None;
                }
                return Effect::Draft { text, close };
            }
        }
        if key.kind == KeyEventKind::Press {
            let absolute = match (key.code, key.modifiers) {
                (KeyCode::Char('y'), KeyModifiers::NONE) => Some(false),
                (KeyCode::Char('Y'), KeyModifiers::NONE | KeyModifiers::SHIFT)
                | (KeyCode::Char('y'), KeyModifiers::SHIFT) => Some(true),
                _ => None,
            };
            if let Some(absolute) = absolute {
                return self.yank(absolute);
            }
        }
        if self.review_enabled
            && self.tab == Tab::Files
            && self.files.as_mut().unwrap().handle_review_key(key, base)
        {
            self.status = None;
            return Effect::None;
        }
        if key.code != KeyCode::Esc {
            self.status = None;
        }
        if self.tab == Tab::Files {
            self.files.as_mut().unwrap().handle_key(key);
            return Effect::None;
        }
        if self.tab == Tab::Git {
            let git = self.git.as_mut().unwrap();
            if key.kind == KeyEventKind::Press
                && (key.code == KeyCode::Char('o')
                    || (key.code == KeyCode::Enter && git.enter_opens_file()))
            {
                if let Some((path, location)) = git.file_to_open() {
                    self.open_file(path, location);
                }
                return Effect::None;
            }
            if !git.handle_key(key) && key.code == KeyCode::Char('r') {
                git.refresh(&self.context);
            }
        }
        Effect::None
    }

    fn yank(&self, absolute: bool) -> Effect {
        let (selection, path) = match self.tab {
            Tab::Git => {
                let git = self.git.as_ref().unwrap();
                (
                    (!absolute).then(|| git.visual_text()).flatten(),
                    git.copy_path(absolute),
                )
            }
            Tab::Files => {
                let files = self.files.as_ref().unwrap();
                (
                    (!absolute).then(|| files.visual_text()).flatten(),
                    files.copy_path(absolute),
                )
            }
            Tab::Copy => return Effect::None,
        };
        selection.map_or_else(
            || path.map_or(Effect::None, Effect::CopyPath),
            Effect::CopyText,
        )
    }

    pub fn open_reference_path(&mut self, path: &Path, location: FileLocation) -> io::Result<()> {
        let (path, metadata) = self.context.resolve_reference(path)?;
        if metadata.is_dir() {
            path.read_dir()?;
            let path = path.canonicalize().unwrap_or(path);
            self.files.get_or_insert_with(|| Files::new(&self.context));
            self.switch_tab(Tab::Files);
            self.files.as_mut().unwrap().browse_directory(path);
        } else if metadata.is_file() {
            self.open_file(path, location);
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected a file or directory",
            ));
        }
        Ok(())
    }

    fn open_file(&mut self, path: PathBuf, location: FileLocation) {
        self.switch_tab(Tab::Files);
        self.files.as_mut().unwrap().open_file(path, location);
    }

    pub fn switch_tab(&mut self, tab: Tab) {
        if tab == self.tab {
            return;
        }
        self.menu = None;
        if let Some(files) = &mut self.files {
            files.leave();
        }
        if matches!(tab, Tab::Files) && self.files.is_none() {
            let mut files = Files::new(&self.context);
            files.refresh();
            self.files = Some(files);
        }
        if let Some(git) = &mut self.git {
            git.leave();
        }
        if matches!(tab, Tab::Git) && self.git.is_none() {
            self.git = Some(GitView::new(&self.context));
        }
        self.status = None;
        self.tab = tab;
    }

    pub(super) fn picture(&self) -> Option<&Picture> {
        match self.tab {
            Tab::Copy => None,
            Tab::Files => self.files.as_ref().and_then(Files::picture),
            Tab::Git => self.git.as_ref().and_then(GitView::picture),
        }
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        statusbar_background: Color,
        focused: bool,
    ) -> Option<Rect> {
        if self.tab == Tab::Copy || area.is_empty() {
            return None;
        }
        theme::paint(frame, area, Color::Reset);
        let focused = focused && self.menu.is_none();
        self.draw_workspace(frame, area, statusbar_background, focused)
    }

    pub fn draw_help(&mut self, frame: &mut Frame, style: HelpStyle) {
        if let Some(mut menu) = self.menu.take() {
            menu.draw(frame, frame.area(), self.help_rows(), style);
            self.menu = Some(menu);
        }
    }

    fn draw_workspace(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        footer_background: Color,
        focused: bool,
    ) -> Option<Rect> {
        let [body, footer] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(area);
        let width = usize::from(footer.width);
        let ((left, cursor), image_area) = if self.tab == Tab::Files {
            let files = self.files.as_mut().unwrap();
            let image_area = files.draw(frame, body, focused);
            let left = match self.status.as_deref().or(files.status()) {
                Some(notice) => (status_notice(notice), None),
                None => files.status_line(width),
            };
            (left, image_area)
        } else {
            let git = self.git.as_mut().unwrap();
            let image_area = git.draw(frame, body, focused);
            let left = match self.status.as_deref().or(git.status()) {
                Some(notice) => (status_notice(notice), None),
                None => git.status_line(width),
            };
            (left, image_area)
        };
        theme::paint(frame, footer, footer_background);
        frame.render_widget(left, footer);
        if let Some(column) = cursor.filter(|_| focused && !footer.is_empty()) {
            frame.set_cursor_position(Position::new(
                footer.x + column.min(footer.width - 1),
                footer.y,
            ));
        }
        image_area
    }
}

fn status_notice(notice: &str) -> Line<'static> {
    Line::styled(
        format!(" {}", display_text(notice)),
        Style::new().fg(theme::CYAN),
    )
}

fn display_text(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend, widgets::Paragraph};

    #[test]
    fn file_preview_starts_with_source_and_uses_the_host_color_on_the_footer() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("notes.txt");
        std::fs::write(&path, "first line\nsecond line\nthird line\n").unwrap();
        let mut app = App::new(SessionContext {
            cwd: Some(directory.path().to_owned()),
            ..Default::default()
        });
        app.open_file(
            path,
            FileLocation {
                row: Some(1),
                end_row: Some(2),
                col: None,
            },
        );
        let mut terminal = Terminal::new(TestBackend::new(50, 6)).unwrap();
        let footer_background = Color::Rgb(35, 36, 48);
        let help_style = HelpStyle {
            text: Color::White,
            background: theme::BASE,
            border: Color::Gray,
            accent: Color::Blue,
        };
        terminal
            .draw(|frame| {
                let area = frame.area();
                frame.render_widget(
                    Paragraph::new("Old pane content").style(Style::new().bg(Color::Red)),
                    area,
                );
                app.draw(frame, area, footer_background, true);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 0)].symbol(), "1");
        assert_eq!(buffer[(3, 0)].symbol(), "f");
        assert_eq!(buffer[(49, 1)].bg, theme::TEXT_SELECTION_BACKGROUND);
        assert_eq!(buffer[(49, 2)].bg, Color::Reset);
        assert_eq!(buffer[(0, 4)].bg, Color::Reset);
        assert_eq!(buffer[(49, 5)].bg, footer_background);

        app.event(Event::Key(KeyEvent::new(
            KeyCode::Char('-'),
            KeyModifiers::NONE,
        )));
        for width in [50, 100] {
            let mut terminal = Terminal::new(TestBackend::new(width, 6)).unwrap();
            terminal
                .draw(|frame| {
                    app.draw(frame, frame.area(), footer_background, true);
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[(0, 0)].bg, Color::Reset);
            assert_eq!(buffer[(0, 0)].symbol(), ".");
            assert_eq!(buffer[(0, 1)].symbol(), ".");
            assert_eq!(buffer[(1, 1)].symbol(), ".");
            assert_eq!(buffer[(0, 2)].symbol(), "n");
            assert_eq!(buffer[(0, 2)].bg, theme::NAVIGATOR_ROW);
            assert_eq!(buffer[(width - 1, 2)].bg, theme::NAVIGATOR_ROW);
            assert_eq!(buffer[(width - 1, 5)].bg, footer_background);
            assert!(!buffer.content().iter().any(|cell| cell.symbol() == "│"));
        }

        app.event(Event::Key(KeyEvent::new(
            KeyCode::Char('?'),
            KeyModifiers::NONE,
        )));
        let mut terminal = Terminal::new(TestBackend::new(100, 32)).unwrap();
        let area = app.help_area(Rect::new(0, 0, 100, 32)).unwrap();
        assert_eq!(area.x, 21);
        terminal
            .draw(|frame| {
                app.draw(frame, Rect::new(60, 1, 40, 31), footer_background, true);
                app.draw_help(frame, help_style);
            })
            .unwrap();
        let corner = &terminal.backend().buffer()[(area.x, area.y)];
        assert_eq!(corner.symbol(), "┌");
        assert_eq!(corner.fg, help_style.border);
    }

    #[test]
    fn q_closes_files_only_after_inputs_and_overlays_are_handled() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("notes.txt");
        std::fs::write(&path, "notes").unwrap();
        let mut app = App::new(SessionContext {
            cwd: Some(directory.path().to_owned()),
            ..Default::default()
        });
        app.open_file(path, FileLocation::default());
        let press =
            |app: &mut App, code| app.event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
        let q = KeyCode::Char('q');

        press(&mut app, KeyCode::Char('/'));
        assert!(matches!(press(&mut app, q), Effect::None));
        assert!(app.preview_search_editing());
        press(&mut app, KeyCode::Esc);

        press(&mut app, KeyCode::Char('?'));
        assert!(app.menu.is_some());
        assert!(matches!(press(&mut app, q), Effect::None));
        assert!(app.menu.is_none());

        app.set_review_enabled(true);
        press(&mut app, KeyCode::Char('c'));
        assert!(matches!(press(&mut app, q), Effect::None));
        assert!(app.files.as_ref().unwrap().editing_comment());
        press(&mut app, KeyCode::Esc);
        assert!(matches!(press(&mut app, q), Effect::Close));
    }

    #[test]
    fn opens_relative_directories_and_rejects_missing_paths() {
        let directory = tempfile::tempdir().unwrap();
        let nested = directory.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join("notes.txt"), "notes").unwrap();
        let mut app = App::new(SessionContext {
            cwd: Some(directory.path().to_owned()),
            ..Default::default()
        });
        let location = FileLocation::default();
        let error = app
            .open_reference_path(Path::new("missing/"), location)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(app.tab(), Tab::Copy);

        app.open_reference_path(Path::new("./nested/"), location)
            .unwrap();
        assert_eq!(app.tab(), Tab::Files);
        assert_eq!(
            app.files.as_ref().unwrap().current_path(),
            Some(nested.canonicalize().unwrap())
        );
    }

    #[test]
    fn files_review_actions_require_an_agent() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("example.txt");
        std::fs::write(&path, "example\n").unwrap();
        let mut app = App::new(SessionContext {
            cwd: Some(directory.path().to_owned()),
            ..Default::default()
        });
        app.open_file(path, FileLocation::default());
        let press =
            |app: &mut App, code| app.event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
        for key in ['c', 'a', 's', 'S'] {
            assert!(matches!(press(&mut app, KeyCode::Char(key)), Effect::None));
        }
        assert!(!app.files.as_ref().unwrap().editing_comment());

        app.set_review_enabled(true);
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::Char('c'));
        assert!(app.files.as_ref().unwrap().editing_comment());

        app.set_review_enabled(false);
        assert!(!app.files.as_ref().unwrap().editing_comment());
        assert!(matches!(press(&mut app, KeyCode::Char('S')), Effect::None));

        app.set_review_enabled(true);
        assert!(
            matches!(press(&mut app, KeyCode::Char('S')), Effect::Draft { text, close: true } if text.contains("example.txt"))
        );
    }
    #[test]
    fn files_review_sends_only_the_current_preview_and_discards_it_on_leave() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first.txt");
        let second = directory.path().join("second.txt");
        std::fs::write(&first, "one\ntwo\n").unwrap();
        std::fs::write(&second, "three\nfour\n").unwrap();
        let mut app = App::new(SessionContext {
            cwd: Some(directory.path().to_owned()),
            ..Default::default()
        });
        app.set_review_enabled(true);
        app.open_file(first.clone(), FileLocation::default());
        let press =
            |app: &mut App, code| app.event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
        assert!(
            matches!(press(&mut app, KeyCode::Char('y')), Effect::CopyPath(path) if path == Path::new("first.txt"))
        );
        let absolute = first.canonicalize().unwrap();
        assert!(
            matches!(press(&mut app, KeyCode::Char('Y')), Effect::CopyPath(path) if path == absolute)
        );
        press(&mut app, KeyCode::Char('c'));
        for ch in "A file comment".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);
        assert!(matches!(
            press(&mut app, KeyCode::Char('s')),
            Effect::Draft { text, close: false }
                if text == "[first.txt]\nA file comment"
        ));
        assert!(matches!(
            press(&mut app, KeyCode::Char('S')),
            Effect::Draft { text, close: true }
                if text == "[first.txt]\nA file comment"
        ));
        press(&mut app, KeyCode::Char('-'));
        assert!(matches!(press(&mut app, KeyCode::Char('s')), Effect::None));
        app.open_file(second, FileLocation::default());
        press(&mut app, KeyCode::Char('v'));
        press(&mut app, KeyCode::Char('j'));
        assert!(matches!(
            press(&mut app, KeyCode::Char('s')),
            Effect::Draft { text, close: false } if text == "[second.txt:1-2]"
        ));
        app.open_file(first, FileLocation::default());
        assert!(matches!(press(&mut app, KeyCode::Char('s')), Effect::None));
    }
}
