//! Directory browsing, file previews, and per-file review comments.

use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ignore::WalkBuilder;
use ratatui::style::Stylize;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Position, Rect},
    style::Style,
    text::{Line, Span},
    widgets::{List, ListState, Paragraph},
};
use unicode_width::UnicodeWidthStr;

use crate::{context::SessionContext, refs::FileLocation};

use super::{
    comment, display_text, menu,
    mouse::{self, ListHit},
    preview::{Picture, Preview},
    theme,
};

struct Entry {
    relative: PathBuf,
    directory: bool,
}

fn read_directory(directory: &Path, show_all: bool) -> Vec<Entry> {
    let mut children = WalkBuilder::new(directory)
        .require_git(false)
        .standard_filters(!show_all)
        .max_depth(Some(1))
        .build()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let kind = entry.file_type()?;
            let relative = entry.path().strip_prefix(directory).ok()?;
            if relative.as_os_str().is_empty() {
                return None;
            }
            let directory = kind.is_dir() || (kind.is_symlink() && entry.path().is_dir());
            if directory || kind.is_file() || (kind.is_symlink() && entry.path().is_file()) {
                Some(Entry {
                    relative: relative.to_owned(),
                    directory,
                })
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    children.sort_unstable_by(|a, b| (!a.directory, &a.relative).cmp(&(!b.directory, &b.relative)));
    [".", ".."]
        .into_iter()
        .map(|name| Entry {
            relative: name.into(),
            directory: true,
        })
        .chain(children)
        .collect()
}

#[derive(Default)]
struct FileReview {
    cited: bool,
    comment: Option<String>,
}

impl FileReview {
    fn has_file_item(&self) -> bool {
        self.cited || self.comment.is_some()
    }
}

pub(super) struct Files {
    root: Option<PathBuf>,
    directory: Option<PathBuf>,
    entries: Vec<Entry>,
    visible: Vec<usize>,
    list: ListState,
    pending_g: bool,
    query: String,
    search_before_edit: Option<String>,
    show_all: bool,
    preview_path: Option<PathBuf>,
    preview_location: FileLocation,
    preview: Option<Preview>,
    preview_error: Option<String>,
    review: FileReview,
    file_editor: Option<comment::Comment>,
    notice: Option<String>,
    list_hit: ListHit,
    preview_area: Rect,
    file_comment_area: Rect,
}

impl Files {
    pub fn new(context: &SessionContext) -> Self {
        let root = project_root(context).map(|path| path.canonicalize().unwrap_or(path));
        Self {
            directory: root.clone(),
            root,
            entries: Vec::new(),
            visible: Vec::new(),
            list: ListState::default(),
            pending_g: false,
            query: String::new(),
            search_before_edit: None,
            show_all: false,
            preview_path: None,
            preview_location: FileLocation::default(),
            preview: None,
            preview_error: None,
            review: FileReview::default(),
            file_editor: None,
            notice: None,
            list_hit: ListHit::default(),
            preview_area: Rect::default(),
            file_comment_area: Rect::default(),
        }
    }

    pub fn refresh(&mut self) {
        let previous = self.selected_relative().map(Path::to_owned);
        self.scan();
        self.select_filtered(previous.as_deref());
        if let Some(path) = self.preview_path.clone() {
            let review = std::mem::take(&mut self.review);
            let selections = self.preview.as_mut().and_then(Preview::take_review);
            self.load_preview(Some(path), self.preview_location);
            self.review = review;
            if let Some((preview, selections)) = self.preview.as_mut().zip(selections) {
                preview.restore_review(selections);
            }
        }
    }

    fn scan(&mut self) {
        self.entries = self
            .directory
            .as_deref()
            .map(|directory| read_directory(directory, self.show_all))
            .unwrap_or_default();
    }

    pub fn browse_directory(&mut self, path: PathBuf) {
        self.leave();
        self.directory = Some(path);
        self.query.clear();
        self.search_before_edit = None;
        self.list = ListState::default();
        self.refresh();
    }

    pub fn open_file(&mut self, mut path: PathBuf, location: FileLocation) {
        self.search_before_edit = None;
        self.notice = None;
        if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
            && parent.is_dir()
        {
            let name = PathBuf::from(name);
            let parent = parent.canonicalize().unwrap_or_else(|_| parent.to_owned());
            path = parent.join(&name);
            if self.directory.as_deref() != Some(parent.as_path()) {
                self.browse_directory(parent);
            }
            if !self.entries.iter().any(|entry| entry.relative == name) && !self.show_all {
                self.show_all = true;
                self.scan();
            }
            self.select_filtered(Some(&name));
            if self.selected_relative() != Some(name.as_path()) {
                self.query.clear();
                self.select_filtered(Some(&name));
            }
        }
        self.load_preview(Some(path), location);
    }

    fn selected_entry(&self) -> Option<&Entry> {
        let index = *self.visible.get(self.list.selected()?)?;
        self.entries.get(index)
    }

    fn selected_relative(&self) -> Option<&Path> {
        self.selected_entry().map(|entry| entry.relative.as_path())
    }

    fn apply_filter(&mut self) {
        let selected = self.selected_relative().map(Path::to_owned);
        self.select_filtered(selected.as_deref());
    }

    fn select_filtered(&mut self, selected: Option<&Path>) {
        self.list_hit.follow();
        let query = self.query.to_lowercase();
        let terms: Vec<_> = query.split_whitespace().collect();
        self.visible = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                if terms.is_empty() {
                    return Some(index);
                }
                let name = entry.relative.to_string_lossy().to_lowercase();
                (index >= 2 && terms.iter().all(|term| name.contains(term))).then_some(index)
            })
            .collect();
        let index = selected.and_then(|selected| {
            self.visible
                .iter()
                .position(|&index| self.entries[index].relative == selected)
        });
        self.list
            .select(index.or_else(|| (!self.visible.is_empty()).then_some(0)));
    }

    fn enter_directory(&mut self) {
        let Some(entry) = self.selected_entry().filter(|entry| entry.directory) else {
            return;
        };
        match entry.relative.as_os_str().to_str() {
            Some(".") => self.refresh(),
            Some("..") => self.go_to_parent(),
            _ => {
                let Some(path) = self.selected_path() else {
                    return;
                };
                match path.read_dir() {
                    Ok(_) => self.browse_directory(path),
                    Err(error) => self.notice = Some(format!("Could not open directory: {error}")),
                }
            }
        }
    }

    fn go_to_parent(&mut self) {
        let Some(directory) = self.directory.as_deref() else {
            return;
        };
        if let Some(parent) = directory.parent() {
            let previous = directory.file_name().map(PathBuf::from);
            self.browse_directory(parent.to_owned());
            self.select_filtered(previous.as_deref());
        }
    }

    fn selected_path(&self) -> Option<PathBuf> {
        let directory = self.directory.as_deref()?;
        let relative = self.selected_relative()?;
        Some(match relative.as_os_str().to_str() {
            Some(".") => directory.to_owned(),
            Some("..") => directory.parent().unwrap_or(directory).to_owned(),
            _ => directory.join(relative),
        })
    }

    fn open_selected_file(&mut self) {
        if self.selected_entry().is_some_and(|node| !node.directory) {
            self.search_before_edit = None;
            self.load_preview(self.selected_path(), FileLocation::default());
        }
    }

    fn load_preview(&mut self, path: Option<PathBuf>, location: FileLocation) {
        self.review = FileReview::default();
        self.file_editor = None;
        self.preview = None;
        self.preview_error = None;
        if let Some(path) = &path {
            if path.is_dir() {
                self.preview_error = Some(format!("Directory: {}", path.display()));
            } else {
                match Preview::open(path, location) {
                    Ok(preview) => self.preview = Some(preview),
                    Err(error) => {
                        self.preview_error = Some(format!("{error} · {}", path.display()))
                    }
                }
            }
        }
        self.preview_path = path;
        self.preview_location = location;
    }

    fn move_selection(&mut self, delta: isize) {
        self.list_hit.follow();
        if let Some(position) = self.list.selected() {
            let next = position
                .saturating_add_signed(delta)
                .min(self.visible.len().saturating_sub(1));
            self.list.select(Some(next));
        }
    }

    pub fn editing_search(&self) -> bool {
        self.search_before_edit.is_some()
    }

    pub fn editing_preview_search(&self) -> bool {
        self.preview_search().is_some_and(|search| search.editing)
    }

    fn preview_search(&self) -> Option<&super::search::Search> {
        self.preview.as_ref().and_then(Preview::search)
    }

    pub fn editing_comment(&self) -> bool {
        self.file_editor.is_some() || self.preview.as_ref().is_some_and(Preview::editing_comment)
    }

    pub fn review_text(&mut self, base: Option<&Path>) -> String {
        let Some(path) = self.preview_path.as_deref() else {
            return String::new();
        };
        let base = self.root.as_deref().or(base);
        let mut items = Vec::new();
        if self.review.has_file_item() {
            items.push(comment::format_review_item(
                path,
                base,
                None,
                self.review.comment.as_deref(),
            ));
        }
        if let Some(preview) = &mut self.preview {
            preview.finish_selection();
            items.extend(preview.selections().into_iter().flatten().map(|selection| {
                comment::format_review_item(
                    path,
                    base,
                    Some(selection.range()),
                    selection.comment(),
                )
            }));
        }
        items.join("\n")
    }

    pub fn handle_review_key(&mut self, key: KeyEvent, base: Option<&Path>) -> bool {
        if let Some(editor) = &mut self.file_editor {
            match editor.handle_key(key) {
                comment::Outcome::Editing => {}
                comment::Outcome::Cancelled => self.file_editor = None,
                comment::Outcome::Saved(text) => {
                    self.review.comment = Some(text);
                    self.file_editor = None;
                    self.notice = Some("Comment saved.".into());
                }
            }
            return true;
        }
        if self.editing_comment() {
            if self
                .preview
                .as_mut()
                .is_some_and(|preview| preview.handle_comment(key))
            {
                self.notice = Some("Comment saved.".into());
            }
            return true;
        }
        if !matches!(key.code, KeyCode::Char('a' | 'c'))
            || self.editing_search()
            || key.kind != KeyEventKind::Press
            || key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return false;
        }
        if self.preview_path.is_none() {
            self.open_selected_file();
        }
        let Some(path) = self.preview_path.as_deref().filter(|path| path.is_file()) else {
            self.notice = Some("Select a file first.".into());
            return true;
        };
        let line_review = self.preview.as_mut();
        self.notice = if key.code == KeyCode::Char('c') {
            if let Some(preview) = line_review
                && let Some(started) = preview.start_line_comment(path, base)
            {
                (!started).then(|| "Choose a selection with [ / ].".into())
            } else {
                self.edit_file_comment(base);
                None
            }
        } else if line_review.is_some_and(Preview::finish_selection) {
            Some("Selections saved. Press s to send or S to send and close.".into())
        } else {
            self.review.cited = !self.review.cited;
            Some(if self.review.cited {
                "File reference added.".into()
            } else if self.review.comment.is_some() {
                "File reference removed. The comment is still saved.".into()
            } else {
                "File reference removed.".into()
            })
        };
        true
    }

    fn edit_file_comment(&mut self, base: Option<&Path>) {
        if let Some(path) = &self.preview_path {
            let previous = self.review.comment.as_deref().unwrap_or_default();
            self.file_editor = Some(comment::Comment::new(path, base, None, previous));
        }
    }

    pub fn cancel_comment(&mut self) {
        self.file_editor = None;
        if let Some(preview) = &mut self.preview {
            preview.handle_comment(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        }
        self.notice = None;
    }

    pub fn mouse(
        &mut self,
        action: mouse::Action,
        at: Position,
        base: Option<&Path>,
        review_enabled: bool,
    ) {
        self.pending_g = false;
        if self.editing_comment() {
            return;
        }
        if !self.editing_search()
            && let Some(path) = &self.preview_path
            && let Some(preview) = &mut self.preview
            && (self.preview_area.contains(at)
                || matches!(action, mouse::Action::Drag | mouse::Action::Release))
            && preview.mouse(action, at, review_enabled.then_some((path, base)))
        {
            self.notice = None;
            return;
        }
        if review_enabled
            && action == mouse::Action::Click
            && self.file_comment_area.contains(at)
            && !self.editing_search()
        {
            self.notice = None;
            self.edit_file_comment(base);
            return;
        }
        if self.preview_path.is_some() {
            return;
        }
        let Some(row) = self.list_hit.row(at) else {
            return;
        };
        match action {
            mouse::Action::Click if row < self.visible.len() => {
                self.notice = None;
                self.list.select(Some(row));
                if self.selected_entry().is_some_and(|node| node.directory) {
                    self.enter_directory();
                } else {
                    self.open_selected_file();
                }
            }
            mouse::Action::Scroll(delta) => self.list_hit.scroll(delta, self.visible.len()),
            _ => {}
        }
    }

    pub fn leave(&mut self) {
        if self.preview_path.is_some() {
            self.load_preview(None, FileLocation::default());
        }
        self.notice = None;
    }

    pub fn find_files(&mut self) {
        self.leave();
        self.search_before_edit = Some(self.query.clone());
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        let repeated_g = std::mem::take(&mut self.pending_g);
        if self.editing_preview_search() || self.awaiting_find() {
            self.preview.as_mut().unwrap().handle_key(key);
            return;
        }
        if self.preview_path.is_none()
            && key.modifiers == KeyModifiers::CONTROL
            && let KeyCode::Char(direction @ ('d' | 'u')) = key.code
        {
            let half_page = (self.list_hit.area.height / 2).max(1) as isize;
            self.move_selection(if direction == 'd' {
                half_page
            } else {
                -half_page
            });
            self.notice = None;
            return;
        }
        if self.editing_search() {
            self.notice = None;
            match key.code {
                KeyCode::Esc if key.kind == KeyEventKind::Press => {
                    self.query = self.search_before_edit.take().unwrap();
                    self.apply_filter();
                }
                KeyCode::Enter => self.search_before_edit = None,
                KeyCode::Backspace => {
                    self.query.pop();
                    self.apply_filter();
                }
                KeyCode::Up => self.move_selection(-1),
                KeyCode::Down => self.move_selection(1),
                KeyCode::Char(ch)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    self.query.push(ch);
                    self.apply_filter();
                }
                _ => {}
            }
            return;
        }

        if key.code == KeyCode::Esc {
            if key.kind == KeyEventKind::Press {
                if self.preview_path.is_none() && !self.query.is_empty() {
                    self.query.clear();
                    self.apply_filter();
                } else if let Some(preview) = &mut self.preview {
                    preview.escape();
                }
            }
            return;
        }

        self.notice = None;
        if key.kind == KeyEventKind::Press
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            let text_preview = self.preview.as_ref().is_some_and(Preview::is_text);
            match key.code {
                crate::FILE_TREE_KEY | KeyCode::Char('-') | KeyCode::Backspace
                    if self.preview_path.is_some() =>
                {
                    self.leave();
                    return;
                }
                KeyCode::Char('e') if self.preview_path.is_none() => {
                    self.open_selected_file();
                    return;
                }
                KeyCode::Char('f') if !text_preview => {
                    self.find_files();
                    return;
                }
                KeyCode::Char('X') => {
                    self.clear_selections();
                    return;
                }
                _ => {}
            }
        }

        if key.code == KeyCode::Char('r') && key.kind == KeyEventKind::Press {
            self.refresh();
            return;
        }

        if self.preview_path.is_some() {
            if let Some(preview) = &mut self.preview {
                preview.handle_key(key);
            }
            return;
        }

        if key.kind == KeyEventKind::Press {
            match (key.code, key.modifiers) {
                (KeyCode::Char('g'), KeyModifiers::NONE) => {
                    if repeated_g {
                        self.move_selection(isize::MIN);
                    } else {
                        self.pending_g = true;
                    }
                    return;
                }
                (KeyCode::Home, KeyModifiers::NONE) => {
                    self.move_selection(isize::MIN);
                    return;
                }
                (KeyCode::Char('G') | KeyCode::End, KeyModifiers::NONE | KeyModifiers::SHIFT)
                | (KeyCode::Char('g'), KeyModifiers::SHIFT) => {
                    self.move_selection(isize::MAX);
                    return;
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::Char('/') => self.find_files(),
            KeyCode::Char('.') if key.kind == KeyEventKind::Press => {
                self.show_all = !self.show_all;
                self.refresh();
            }
            KeyCode::Enter
                if key.kind == KeyEventKind::Press
                    && self.selected_entry().is_some_and(|entry| entry.directory) =>
            {
                self.enter_directory();
            }
            KeyCode::Right | KeyCode::Char('l') => self.enter_directory(),
            KeyCode::Left | KeyCode::Char('h') => self.go_to_parent(),
            KeyCode::Enter if key.kind == KeyEventKind::Press => self.open_selected_file(),
            _ => {}
        }
    }

    pub fn current_path(&self) -> Option<PathBuf> {
        self.preview_path.clone().or_else(|| self.selected_path())
    }

    pub fn copy_path(&self, absolute: bool) -> Option<PathBuf> {
        let path = self.current_path()?;
        if !absolute && let Some(root) = &self.root {
            return Some(relative_path(&path, root));
        }
        Some(path)
    }

    pub fn awaiting_find(&self) -> bool {
        self.preview.as_ref().is_some_and(Preview::awaiting_find)
    }

    pub fn visual_text(&self) -> Option<String> {
        self.preview.as_ref().and_then(Preview::visual_text)
    }

    pub fn status(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub fn menu_context(&self) -> menu::Context {
        if let Some(path) = &self.preview_path {
            let progress = self.preview.as_ref().and_then(Preview::text_progress);
            let search = self.preview_search();
            menu::Context::FilesPreview {
                text: progress.is_some(),
                markdown: self.preview.as_ref().is_some_and(Preview::is_markdown),
                file: path.is_file(),
                selections: progress.map_or(0, |(_, _, selections, _, _)| selections),
                visual: progress.is_some_and(|(_, _, _, visual, _)| visual),
                searching: search.is_some_and(super::search::Search::is_active),
                matches: search.is_some_and(super::search::Search::has_matches),
            }
        } else {
            menu::Context::FilesTree {
                selected: self.selected_entry().is_some(),
                directory: self.selected_entry().is_some_and(|node| node.directory),
                file: self.selected_entry().is_some_and(|node| !node.directory),
            }
        }
    }

    fn clear_selections(&mut self) {
        if self.preview.as_mut().is_some_and(Preview::clear_selections) {
            self.notice = Some("File selections cleared.".into());
        }
    }

    pub fn status_line(&self, width: usize) -> (Line<'static>, Option<u16>) {
        if let Some((status, cursor)) = self
            .preview_search()
            .and_then(|search| search.status(width))
        {
            return (Line::styled(status, Style::new().fg(theme::AMBER)), cursor);
        }
        if self.preview_path.is_none() {
            let path = self.selected_path().or_else(|| self.directory.clone());
            let text = path
                .as_ref()
                .zip(self.root.as_ref().or(self.directory.as_ref()))
                .map_or_else(String::new, |(path, base)| {
                    let relative = relative_path(path, base);
                    theme::elide_left(&display_text(&relative.to_string_lossy()), width)
                });
            return (Line::raw(text), None);
        }

        let mut spans = Vec::new();
        let progress = self.preview.as_ref().and_then(Preview::text_progress);
        if self.editing_comment() {
            spans.push(Span::styled(
                " COMMENT ",
                Style::new().fg(theme::CYAN).bold(),
            ));
        } else if progress.is_some_and(|(_, _, _, visual, _)| visual) {
            let label = if self.preview.as_ref().is_some_and(Preview::block_visual) {
                " VISUAL BLOCK "
            } else {
                " VISUAL "
            };
            spans.push(Span::styled(label, Style::new().fg(theme::AMBER).bold()));
        }
        if progress.is_some_and(|(_, _, _, _, rendered)| rendered) {
            spans.push(Span::styled(" MD ", Style::new().fg(theme::BLUE).bold()));
        }
        let tail = if let Some((line, total, selections, _, _)) = progress {
            let column = self
                .preview
                .as_ref()
                .and_then(Preview::display_column)
                .unwrap_or(1);
            if selections > 0 {
                format!(" · Ln {line}/{total}, Col {column} · {selections} sel")
            } else {
                format!(" · Ln {line}/{total}, Col {column}")
            }
        } else {
            self.picture().map_or_else(String::new, |picture| {
                format!(" · {}", picture.information())
            })
        };
        if let Some(path) = &self.preview_path {
            let relative = self
                .root
                .as_ref()
                .and_then(|root| path.strip_prefix(root).ok())
                .unwrap_or(path.as_path());
            let path = display_text(&relative.to_string_lossy());
            let used = spans.iter().map(Span::width).sum::<usize>() + tail.width();
            spans.push(Span::raw(format!(
                " {}",
                trim_status_path(&path, width, used)
            )));
        }
        spans.push(Span::raw(tail));
        (Line::from(spans), None)
    }

    pub fn picture(&self) -> Option<&Picture> {
        self.preview.as_ref().and_then(Preview::picture)
    }

    pub fn draw(&mut self, frame: &mut Frame, area: Rect, focused: bool) -> Option<Rect> {
        self.list_hit.area = Rect::default();
        self.preview_area = Rect::default();
        self.file_comment_area = Rect::default();
        if self.preview_path.is_some() {
            return self.draw_preview(frame, area, focused);
        }
        let editing = self.editing_search();
        let search_rows = u16::from(editing || !self.query.is_empty());
        let [search, items] =
            Layout::vertical([Constraint::Length(search_rows), Constraint::Min(0)]).areas(area);
        if !search.is_empty() {
            let reserved = 1 + usize::from(editing);
            let query = theme::elide_left(
                &display_text(&self.query),
                usize::from(search.width).saturating_sub(reserved),
            );
            let prompt = Line::raw(format!("/{query}"));
            if editing && focused {
                let column = (prompt.width() as u16).min(search.width - 1);
                frame.set_cursor_position(Position::new(search.x + column, search.y));
            }
            frame.render_widget(prompt, search);
        }

        if self.visible.is_empty() {
            let message = if self.directory.is_none() {
                "No working directory."
            } else if self.query.is_empty() {
                "No files."
            } else {
                "No matching files."
            };
            frame.render_widget(Line::raw(message), items);
        } else {
            // Build only the visible rows. ListState still tracks a global selection.
            let capacity = usize::from(items.height);
            if capacity > 0 {
                let selected = self.list.selected().unwrap_or_default();
                let selected_entry = self
                    .list
                    .selected()
                    .and_then(|selected| self.visible.get(selected).copied());
                let offset = self.list_hit.offset(items, self.visible.len(), &self.list);
                *self.list.offset_mut() = offset;
                let files = self
                    .visible
                    .iter()
                    .skip(offset)
                    .take(capacity)
                    .map(|&index| {
                        let entry = &self.entries[index];
                        let color = if entry.directory {
                            theme::BLUE
                        } else {
                            theme::TEXT
                        };
                        let name_style = if selected_entry == Some(index) {
                            Style::new().fg(theme::SELECTED_ROW_TEXT).bold()
                        } else {
                            Style::new().fg(color)
                        };
                        let mut name = display_text(&entry.relative.to_string_lossy());
                        if entry.directory && index >= 2 {
                            name.push('/');
                        }
                        Line::styled(name, name_style)
                    })
                    .collect::<Vec<_>>();
                let local = selected.checked_sub(offset).filter(|&row| row < capacity);
                let mut state = ListState::default().with_selected(local);
                frame.render_stateful_widget(
                    List::new(files).highlight_style(theme::list_selection(focused)),
                    items,
                    &mut state,
                );
            }
        }

        None
    }

    fn draw_preview(&mut self, frame: &mut Frame, mut area: Rect, focused: bool) -> Option<Rect> {
        if let Some(editor) = &self.file_editor {
            let [card, body] =
                Layout::vertical([Constraint::Length(4), Constraint::Min(0)]).areas(area);
            editor.draw(frame, card, focused);
            area = body;
        } else if let Some(path) = &self.preview_path
            && let Some(text) = self.review.comment.as_deref()
        {
            let label = comment::reference_label(path, self.root.as_deref(), None);
            let body = comment::draw_file_comment(frame, area, &label, text);
            self.file_comment_area = Rect {
                height: body.y - area.y,
                ..area
            };
            area = body;
        }
        if area.is_empty() {
            return None;
        }
        if let Some(preview) = &mut self.preview {
            self.preview_area = area;
            return preview.draw_content(frame, area, focused && self.file_editor.is_none());
        }
        let text = self
            .preview_error
            .as_deref()
            .unwrap_or("Select a file to preview.");
        frame.render_widget(
            Paragraph::new(display_text(text)).wrap(ratatui::widgets::Wrap { trim: true }),
            area,
        );
        None
    }
}

fn relative_path(path: &Path, base: &Path) -> PathBuf {
    for (levels, ancestor) in base.ancestors().enumerate() {
        if let Ok(suffix) = path.strip_prefix(ancestor) {
            let mut relative: PathBuf = std::iter::repeat_n("..", levels).collect();
            if !suffix.as_os_str().is_empty() {
                relative.push(suffix);
            }
            return if relative.as_os_str().is_empty() {
                ".".into()
            } else {
                relative
            };
        }
    }
    path.to_owned()
}

fn trim_status_path(path: &str, width: usize, other: usize) -> String {
    let available = width.saturating_sub(1);
    let budget = available.saturating_sub(other).max(available.min(12));
    theme::elide_left(path, budget)
}

fn project_root(context: &SessionContext) -> Option<PathBuf> {
    context
        .git_root
        .as_deref()
        .or_else(|| context.working_dir())
        .map(Path::to_owned)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use ratatui::{Terminal, backend::TestBackend};

    use super::*;

    fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn browse(root: &Path) -> Files {
        let mut files = Files::new(&SessionContext {
            git_root: Some(root.to_owned()),
            foreground_cwd: Some(root.join("other")),
            ..SessionContext::default()
        });
        files.refresh();
        files
    }

    fn visible(files: &Files) -> Vec<&str> {
        files
            .visible
            .iter()
            .map(|&index| files.entries[index].relative.to_str().unwrap())
            .collect()
    }

    fn press(files: &mut Files, key: KeyCode) {
        files.handle_key(KeyEvent::new(key, KeyModifiers::NONE));
    }

    #[test]
    fn sorts_directories_before_files_at_each_level() {
        let temp = tempfile::tempdir().unwrap();
        for path in [
            "a.txt", "z.txt", "b/a.txt", "b/z/y", "b/z/b", "b/d/z", "c/t",
        ] {
            write(temp.path(), path, "");
        }
        fs::create_dir(temp.path().join("empty")).unwrap();
        let files = browse(temp.path());
        assert_eq!(
            visible(&files),
            [".", "..", "b", "c", "empty", "a.txt", "z.txt"]
        );
        assert_eq!(files.status_line(80).0, Line::raw("."));
    }

    #[test]
    fn enters_directories_and_reselects_the_child_on_the_way_back() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        write(&project, "dir/nested/note.txt", "note");
        write(&project, "top.txt", "top");
        let mut files = browse(&project);
        press(&mut files, KeyCode::Enter);
        assert_eq!(visible(&files), [".", "..", "dir", "top.txt"]);
        files.select_filtered(Some(Path::new("dir")));
        press(&mut files, KeyCode::Enter);
        assert_eq!(visible(&files), [".", "..", "nested"]);
        assert_eq!(files.status_line(80).0, Line::raw("dir"));
        files.select_filtered(Some(Path::new("nested")));
        press(&mut files, KeyCode::Right);
        assert_eq!(visible(&files), [".", "..", "note.txt"]);
        files.select_filtered(Some(Path::new("note.txt")));
        assert_eq!(files.status_line(80).0, Line::raw("dir/nested/note.txt"));
        assert_eq!(files.copy_path(false), Some("dir/nested/note.txt".into()));
        assert_eq!(
            files.copy_path(true),
            Some(project.canonicalize().unwrap().join("dir/nested/note.txt"))
        );
        assert!(files.preview.is_none());
        files.select_filtered(Some(Path::new("..")));
        press(&mut files, KeyCode::Enter);
        assert_eq!(files.selected_relative(), Some(Path::new("nested")));
        press(&mut files, KeyCode::Char('h'));
        assert_eq!(files.selected_relative(), Some(Path::new("dir")));
        press(&mut files, KeyCode::Left);
        assert_eq!(files.status_line(80).0, Line::raw("."));
        files.list.select(Some(0));
        assert_eq!(files.status_line(80).0, Line::raw(".."));
    }

    #[test]
    fn filters_only_the_current_directory_and_restores_the_list_on_escape() {
        let temp = tempfile::tempdir().unwrap();
        for path in ["src/deep/main.rs", "src/main.rs", "src/test.rs", "main.rs"] {
            write(temp.path(), path, "");
        }
        let mut files = browse(temp.path());
        files.select_filtered(Some(Path::new("src")));
        press(&mut files, KeyCode::Enter);
        assert_eq!(visible(&files), [".", "..", "deep", "main.rs", "test.rs"]);
        press(&mut files, KeyCode::Char('/'));
        for ch in "maIN".chars() {
            press(&mut files, KeyCode::Char(ch));
        }
        assert_eq!(visible(&files), ["main.rs"]);
        assert_eq!(files.status_line(80).0, Line::raw("src/main.rs"));
        press(&mut files, KeyCode::Enter);
        press(&mut files, KeyCode::Char('/'));
        press(&mut files, KeyCode::Char('x'));
        assert!(files.visible.is_empty());
        press(&mut files, KeyCode::Esc);
        assert_eq!(visible(&files), ["main.rs"]);
        press(&mut files, KeyCode::Esc);
        assert_eq!(visible(&files), [".", "..", "deep", "main.rs", "test.rs"]);
    }

    #[test]
    fn opening_a_hidden_file_returns_to_its_containing_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(root, "src/deep/.note.rs", "fn example() {}\n");
        write(root, "src/deep/visible.rs", "");
        write(root, "README.md", "readme");
        let mut files = browse(root);
        let location = FileLocation {
            row: Some(1),
            ..FileLocation::default()
        };
        files.open_file(root.join("src/deep/.note.rs"), location);
        assert!(files.preview.is_some() && files.show_all);
        press(&mut files, KeyCode::Char('r'));
        assert_eq!(files.preview_location, location);
        press(&mut files, KeyCode::Char('-'));
        assert_eq!(files.selected_relative(), Some(Path::new(".note.rs")));
        assert_eq!(files.status_line(80).0, Line::raw("src/deep/.note.rs"));
        press(&mut files, KeyCode::Char('.'));
        assert_eq!(visible(&files), [".", "..", "visible.rs"]);
    }

    #[test]
    fn scans_only_one_directory_level() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), ".gitignore", "*.log\n");
        write(temp.path(), "src/ignored.log", "");
        for i in 0..151 {
            write(temp.path(), &format!("src/nested/file{i}.rs"), "");
        }
        let mut files = browse(temp.path());
        assert_eq!(visible(&files), [".", "..", "src"]);
        files.select_filtered(Some(Path::new("src")));
        press(&mut files, KeyCode::Right);
        assert_eq!(visible(&files), [".", "..", "nested"]);
        press(&mut files, KeyCode::Char('.'));
        assert_eq!(visible(&files), [".", "..", "nested", "ignored.log"]);
        press(&mut files, KeyCode::Char('.'));
        files.select_filtered(Some(Path::new("nested")));
        press(&mut files, KeyCode::Enter);
        assert_eq!(files.visible.len(), 153);
    }

    #[test]
    fn moves_by_half_pages_and_between_ends_with_shared_focus_colors() {
        let temp = tempfile::tempdir().unwrap();
        for index in 0..20 {
            write(temp.path(), &format!("file{index:02}.txt"), "");
        }
        let mut files = browse(temp.path());
        let mut terminal = Terminal::new(TestBackend::new(48, 8)).unwrap();
        terminal
            .draw(|frame| {
                files.draw(frame, frame.area(), true);
            })
            .unwrap();
        let control = |code| KeyEvent::new(KeyCode::Char(code), KeyModifiers::CONTROL);
        files.handle_key(control('d'));
        assert_eq!(files.selected_relative(), Some(Path::new("file02.txt")));
        files.handle_key(control('u'));
        assert_eq!(files.selected_relative(), Some(Path::new(".")));
        press(&mut files, KeyCode::Char('G'));
        assert_eq!(files.selected_relative(), Some(Path::new("file19.txt")));
        files.handle_key(control('d'));
        assert_eq!(files.selected_relative(), Some(Path::new("file19.txt")));
        press(&mut files, KeyCode::Char('g'));
        assert_eq!(files.selected_relative(), Some(Path::new("file19.txt")));
        press(&mut files, KeyCode::Char('g'));
        assert_eq!(files.selected_relative(), Some(Path::new(".")));

        for (focused, color) in [(true, theme::NAVIGATOR_ROW), (false, theme::ACTIVE_ROW)] {
            terminal
                .draw(|frame| {
                    files.draw(frame, frame.area(), focused);
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[(0, 0)].symbol(), ".");
            assert_eq!(buffer[(0, 0)].fg, theme::SELECTED_ROW_TEXT);
            assert_eq!(buffer[(47, 0)].bg, color);
        }
    }

    #[test]
    fn image_preview_and_tree_each_use_the_full_area() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("assets");
        fs::create_dir(&folder).unwrap();
        let image = folder.join("icon.png");
        image::DynamicImage::new_rgba8(2, 2).save(&image).unwrap();
        let mut files = browse(temp.path());
        let mut terminal = Terminal::new(TestBackend::new(100, 15)).unwrap();
        terminal
            .draw(|frame| {
                assert_eq!(files.draw(frame, frame.area(), true), None);
            })
            .unwrap();
        assert!(files.picture().is_none());
        files.mouse(mouse::Action::Click, Position::new(99, 2), None, false);
        terminal
            .draw(|frame| {
                assert_eq!(files.draw(frame, frame.area(), true), None);
            })
            .unwrap();
        files.mouse(mouse::Action::Click, Position::new(99, 2), None, false);
        let image = image.canonicalize().unwrap();
        assert_eq!(files.current_path(), Some(image.clone()));
        terminal
            .draw(|frame| {
                assert_eq!(files.draw(frame, frame.area(), true), Some(frame.area()));
            })
            .unwrap();
        press(&mut files, crate::FILE_TREE_KEY);
        assert_eq!(files.current_path(), Some(image));
        assert!(files.picture().is_none());
        terminal
            .draw(|frame| {
                assert_eq!(files.draw(frame, frame.area(), true), None);
            })
            .unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("icon.png"));
    }
}
