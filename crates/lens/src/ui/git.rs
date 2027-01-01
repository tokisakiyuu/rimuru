//! Git change groups, commit navigation, and an interactive diff preview.

use std::{borrow::Cow, collections::BTreeSet, ops::Range, path::PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::Stylize;
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::Style,
    text::{Line, Span},
    widgets::{List, ListItem, ListState, Paragraph, Wrap},
};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    context::SessionContext,
    git::{self, Change, Commit, Content, Diff, DiffLine, Group, LineKind, Stats},
    refs::FileLocation,
};

use super::{
    display_text,
    mouse::{self, ListHit},
    preview::{Picture, Preview},
    search::{self, Search},
    text_motion::{block_row, column_at_cell, grapheme_cells, word_target},
    theme,
};

enum Detail {
    Patch(Diff),
    Image(Preview),
    Message(String),
}

#[derive(Clone, Copy)]
enum ListRow {
    Header(Group),
    File(Group, usize),
    Empty(Group),
}

impl ListRow {
    fn group(self) -> Group {
        match self {
            Self::Header(group) | Self::File(group, _) | Self::Empty(group) => group,
        }
    }
}

pub(super) struct GitView {
    root: Option<PathBuf>,
    changes: Vec<Change>,
    commit: Option<Commit>,
    commit_depth: usize,
    collapsed: BTreeSet<Group>,
    rows: Vec<ListRow>,
    list: ListState,
    scan_error: Option<String>,
    detail: Option<Detail>,
    scroll: DiffScroll,
    pending_g: bool,
    notice: Option<String>,
    list_hit: ListHit,
    detail_area: Rect,
}

impl GitView {
    pub fn new(context: &SessionContext) -> Self {
        let mut view = Self {
            root: context.git_root.clone(),
            changes: Vec::new(),
            commit: None,
            commit_depth: 0,
            collapsed: BTreeSet::new(),
            rows: Vec::new(),
            list: ListState::default(),
            scan_error: None,
            detail: None,
            scroll: DiffScroll::default(),
            pending_g: false,
            notice: None,
            list_hit: ListHit::default(),
            detail_area: Rect::default(),
        };
        view.refresh(context);
        view
    }

    pub fn refresh(&mut self, context: &SessionContext) {
        let previous = if self.root == context.git_root {
            self.selection_key()
        } else {
            self.collapsed.clear();
            self.commit_depth = 0;
            None
        };
        self.root.clone_from(&context.git_root);
        self.scan_error = None;
        self.notice = None;
        self.commit = None;
        self.changes.clear();
        if let Some(root) = &self.root {
            match git::changes(root) {
                Ok(changes) => self.changes = changes,
                Err(error) => self.scan_error = Some(error.to_string()),
            }
            let mut commit = git::commit(root, self.commit_depth);
            if matches!(commit, Ok(None)) && self.commit_depth != 0 {
                self.commit_depth = 0;
                commit = git::commit(root, 0);
            }
            match commit {
                Ok(commit) => self.commit = commit,
                Err(error) if self.scan_error.is_none() => {
                    self.scan_error = Some(error.to_string())
                }
                Err(_) => {}
            }
        }
        self.rebuild_list(previous);
    }

    fn group_changes(&self, group: Group) -> &[Change] {
        if group == Group::Commit {
            return self.commit.as_ref().map_or(&[], |commit| &commit.changes);
        }
        let start = self.changes.partition_point(|change| change.group < group);
        let end = self.changes.partition_point(|change| change.group <= group);
        &self.changes[start..end]
    }

    fn selected_row(&self) -> Option<ListRow> {
        self.rows.get(self.list.selected()?).copied()
    }

    fn selection_key(&self) -> Option<(Group, Option<PathBuf>)> {
        Some((
            self.selected_row()?.group(),
            self.selected().map(|change| change.path.clone()),
        ))
    }

    fn rebuild_list(&mut self, previous: Option<(Group, Option<PathBuf>)>) {
        let mut rows = Vec::new();
        for group in Group::ALL {
            let count = self.group_changes(group).len();
            if count == 0 && (group == Group::Staged || self.root.is_none()) {
                continue;
            }
            rows.push(ListRow::Header(group));
            if !self.collapsed.contains(&group) {
                if count == 0 {
                    rows.push(ListRow::Empty(group));
                } else {
                    rows.extend((0..count).map(|index| ListRow::File(group, index)));
                }
            }
        }
        self.rows = rows;
        let selected = previous
            .and_then(|(group, path)| {
                let header = self
                    .rows
                    .iter()
                    .position(|row| matches!(row, ListRow::Header(current) if *current == group))?;
                let Some(path) = path.filter(|_| !self.collapsed.contains(&group)) else {
                    return Some(header);
                };
                let changes = self.group_changes(group);
                Some(
                    changes
                        .iter()
                        .position(|change| change.path == path)
                        .map_or(header + usize::from(!changes.is_empty()), |index| {
                            header + 1 + index
                        }),
                )
            })
            .or_else(|| {
                self.rows
                    .iter()
                    .position(|row| matches!(row, ListRow::File(..)))
            })
            .or_else(|| (!self.rows.is_empty()).then_some(0));
        self.list_hit.follow();
        self.list.select(selected);
        if self.detail.is_some() {
            self.load_detail();
        }
    }

    fn fold_group(&mut self, group: Group, collapse: bool) {
        if collapse {
            self.collapsed.insert(group);
        } else {
            self.collapsed.remove(&group);
        }
        self.rebuild_list(Some((group, None)));
    }

    fn switch_commit(&mut self, older: bool) {
        let Some(root) = &self.root else { return };
        let depth = if older {
            self.commit_depth + 1
        } else if let Some(depth) = self.commit_depth.checked_sub(1) {
            depth
        } else {
            self.notice = Some("Already at HEAD.".into());
            return;
        };
        match git::commit(root, depth) {
            Ok(Some(commit)) => {
                let previous = self.selection_key();
                self.commit = Some(commit);
                self.commit_depth = depth;
                self.rebuild_list(previous);
            }
            Ok(None) => self.notice = Some("No older commit in the available history.".into()),
            Err(error) => self.notice = Some(format!("Could not load commit: {error}")),
        }
    }

    pub fn leave(&mut self) {
        self.detail = None;
        self.scroll = DiffScroll::default();
        self.notice = None;
    }

    fn selected(&self) -> Option<&Change> {
        match self.selected_row()? {
            ListRow::Header(_) | ListRow::Empty(_) => None,
            ListRow::File(group, index) => self.group_changes(group).get(index),
        }
    }

    pub fn full_path(&self) -> Option<PathBuf> {
        Some(self.root.as_ref()?.join(&self.selected()?.path))
    }

    pub fn copy_path(&self, absolute: bool) -> Option<PathBuf> {
        if !absolute {
            return Some(self.selected()?.path.clone());
        }
        self.full_path()
    }

    fn load_detail(&mut self) {
        self.scroll = DiffScroll::default();
        self.detail = self
            .root
            .as_deref()
            .zip(self.selected())
            .map(|(root, change)| {
                let result = if change.group == Group::Commit {
                    self.commit.as_ref().unwrap().content(root, change)
                } else {
                    git::content(root, change)
                };
                match result {
                    Ok(Content::Patch(diff)) => Detail::Patch(diff),
                    Ok(Content::Image) => {
                        match Preview::open(&root.join(&change.path), FileLocation::default()) {
                            Ok(preview) => Detail::Image(preview),
                            Err(error) => Detail::Message(error.to_string()),
                        }
                    }
                    Ok(Content::Message(message)) => Detail::Message(message.into()),
                    Err(error) => Detail::Message(error.to_string()),
                }
            });
        if let Some(Detail::Patch(diff)) = &self.detail {
            self.scroll = DiffScroll::new(diff);
        }
    }

    pub fn mouse(&mut self, action: mouse::Action, at: Position) -> bool {
        self.pending_g = false;
        if action == mouse::Action::Release {
            let open = self.scroll.open_on_release
                && self.scroll.row_at(at) == Some(self.scroll.cursor)
                && self
                    .scroll
                    .drag
                    .as_ref()
                    .is_some_and(|drag| drag.gesture == mouse::Gesture::Pending);
            self.scroll.cancel_click();
            return open;
        }
        if action == mouse::Action::Drag
            && let Some(drag) = &mut self.scroll.drag
        {
            if drag.update(at, true) == mouse::Gesture::HorizontalPan {
                self.scroll.left = drag.horizontal_at(at);
            }
            return false;
        }
        if action == mouse::Action::Click {
            self.scroll.cancel_click();
        }
        if let Some(row) = self.list_hit.row(at) {
            match action {
                mouse::Action::Click => {
                    if let Some(entry) = self.rows.get(row).copied() {
                        self.notice = None;
                        match entry {
                            ListRow::Header(group) => {
                                self.fold_group(group, !self.collapsed.contains(&group))
                            }
                            ListRow::File(..) => {
                                self.select_row(row);
                                self.load_detail();
                            }
                            ListRow::Empty(_) => {}
                        }
                    }
                }
                mouse::Action::Scroll(delta) => self.list_hit.scroll(delta, self.rows.len()),
                _ => {}
            }
        } else if self.detail_area.contains(at)
            && let Some(Detail::Patch(diff)) = &self.detail
        {
            self.scroll.mouse(action, at, diff);
        }
        false
    }

    pub fn menu_context(&self) -> super::menu::Context {
        if self.detail.is_some() {
            super::menu::Context::GitDetail {
                patch: matches!(&self.detail, Some(Detail::Patch(_))),
                hunks: matches!(&self.detail, Some(Detail::Patch(diff)) if !diff.hunks.is_empty()),
                matches: self.scroll.search.has_matches(),
                visual: self.scroll.visual.is_some(),
            }
        } else {
            super::menu::Context::GitList {
                selected: self.selected().is_some(),
                section: self.selected_row().is_some(),
                history: self.commit.is_some()
                    && self
                        .selected_row()
                        .is_some_and(|row| row.group() == Group::Commit),
            }
        }
    }

    pub fn editing_search(&self) -> bool {
        self.scroll.search.editing
    }

    pub fn enter_opens_file(&self) -> bool {
        matches!(self.detail, Some(Detail::Patch(_)))
    }

    fn select_row(&mut self, row: usize) {
        self.list_hit.follow();
        self.list.select(Some(row));
    }

    fn move_selection(&mut self, delta: isize) {
        let Some(row) = self.list.selected() else {
            return;
        };
        let target = row.saturating_add_signed(delta).min(self.rows.len() - 1);
        let selectable = |index: &usize| !matches!(self.rows[*index], ListRow::Empty(_));
        let next = if delta > 0 {
            (target..self.rows.len())
                .find(selectable)
                .or_else(|| (row..target).rev().find(selectable))
        } else {
            (0..=target)
                .rev()
                .find(selectable)
                .or_else(|| (target..row).find(selectable))
        };
        if let Some(next) = next {
            self.select_row(next);
        }
    }

    fn navigate_section(&mut self, code: KeyCode) -> bool {
        let Some(row) = self.selected_row() else {
            return false;
        };
        let group = row.group();
        let collapsed = self.collapsed.contains(&group);
        match code {
            KeyCode::Left | KeyCode::Char('h') if !collapsed => self.fold_group(group, true),
            KeyCode::Enter if matches!(row, ListRow::Header(_)) && collapsed => {
                self.fold_group(group, false)
            }
            KeyCode::Right | KeyCode::Char('l') if collapsed => self.fold_group(group, false),
            KeyCode::Right | KeyCode::Char('l')
                if matches!(row, ListRow::Header(_)) && !self.group_changes(group).is_empty() =>
            {
                self.move_selection(1)
            }
            KeyCode::Char(direction @ ('[' | '<' | ']' | '>'))
                if group == Group::Commit && self.commit.is_some() =>
            {
                self.switch_commit(matches!(direction, '[' | '<'));
            }
            _ => return false,
        }
        true
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.kind == KeyEventKind::Release {
            return true;
        }
        let repeated_g = std::mem::take(&mut self.pending_g);
        if key.code == crate::GIT_LIST_KEY
            && key.kind == KeyEventKind::Press
            && key.modifiers.is_empty()
        {
            self.leave();
            return true;
        }
        if let Some(Detail::Patch(diff)) = &self.detail
            && self.scroll.handle_search(key, diff)
        {
            self.notice = None;
            return true;
        }
        if key.code == KeyCode::Esc {
            self.scroll.visual = None;
            return true;
        }
        self.notice = None;
        if key.code == KeyCode::Char('r') && key.kind == KeyEventKind::Press {
            return false;
        }
        if self.detail.is_some() {
            match key.code {
                KeyCode::Char('-') | KeyCode::Backspace | KeyCode::Enter
                    if key.kind == KeyEventKind::Press && key.modifiers.is_empty() =>
                {
                    self.leave();
                }
                _ => {
                    if let Some(Detail::Patch(diff)) = &self.detail {
                        match key.code {
                            KeyCode::Char('[') => self.scroll.jump(diff, false),
                            KeyCode::Char(']') => self.scroll.jump(diff, true),
                            _ => self.scroll.handle_key(key, diff),
                        }
                    }
                }
            }
            return true;
        }
        if key.kind == KeyEventKind::Press
            && key.modifiers.is_empty()
            && self.navigate_section(key.code)
        {
            return true;
        }
        let half_page = (self.list_hit.area.height / 2).max(1) as isize;
        match (key.code, key.modifiers) {
            (KeyCode::Char('d'), KeyModifiers::CONTROL) => self.move_selection(half_page),
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => self.move_selection(-half_page),
            (KeyCode::Up | KeyCode::Char('k'), KeyModifiers::NONE) => self.move_selection(-1),
            (KeyCode::Down | KeyCode::Char('j'), KeyModifiers::NONE) => self.move_selection(1),
            (KeyCode::Char('g'), KeyModifiers::NONE) if key.kind == KeyEventKind::Press => {
                if repeated_g {
                    self.move_selection(isize::MIN);
                } else {
                    self.pending_g = true;
                }
            }
            (KeyCode::Home, KeyModifiers::NONE) => self.move_selection(isize::MIN),
            (KeyCode::Char('G') | KeyCode::End, KeyModifiers::NONE | KeyModifiers::SHIFT)
            | (KeyCode::Char('g'), KeyModifiers::SHIFT) => self.move_selection(isize::MAX),
            (KeyCode::Enter | KeyCode::Char('e'), KeyModifiers::NONE)
                if key.kind == KeyEventKind::Press =>
            {
                self.load_detail()
            }
            _ => {}
        }
        true
    }

    pub fn file_to_open(&mut self) -> Option<(PathBuf, FileLocation)> {
        let path = self.full_path()?;
        if self.selected()?.group == Group::Commit && !path.is_file() {
            self.notice = Some("This file is no longer in the working tree.".into());
            return None;
        }
        let row = match &self.detail {
            Some(Detail::Patch(diff)) => self.scroll.target_row(diff),
            _ => None,
        };
        Some((
            path,
            FileLocation {
                row,
                ..FileLocation::default()
            },
        ))
    }

    pub fn picture(&self) -> Option<&Picture> {
        match &self.detail {
            Some(Detail::Image(preview)) => preview.picture(),
            _ => None,
        }
    }

    pub fn visual_text(&self) -> Option<String> {
        let Some(Detail::Patch(diff)) = &self.detail else {
            return None;
        };
        self.scroll.visual_text(diff)
    }

    pub fn status_line(&self, width: usize) -> (Line<'static>, Option<u16>) {
        if self.detail.is_some()
            && let Some((status, cursor)) = self.scroll.search.status(width)
        {
            return (Line::raw(status), cursor);
        }
        let text = if let Some(change) = self.selected() {
            let path = display_text(&change.path.to_string_lossy());
            if let Some(image) = self.picture() {
                format!("{path} · {}", image.information())
            } else {
                path
            }
        } else if self
            .selected_row()
            .is_some_and(|row| row.group() == Group::Commit)
        {
            self.commit
                .as_ref()
                .map_or_else(String::new, |commit| display_text(&commit.subject))
        } else {
            String::new()
        };
        let mode = match self.scroll.visual {
            Some(Visual::Characters(..)) => "VISUAL · ",
            Some(Visual::Lines(_)) => "VISUAL LINE · ",
            Some(Visual::Block(..)) => "VISUAL BLOCK · ",
            None => "",
        };
        if mode.is_empty() {
            return (Line::raw(theme::elide_left(&text, width)), None);
        }
        (
            Line::from(vec![
                Span::styled(mode, Style::new().fg(theme::AMBER).bold()),
                Span::raw(theme::elide_left(&text, width.saturating_sub(mode.width()))),
            ]),
            None,
        )
    }

    pub fn status(&self) -> Option<&str> {
        if self.editing_search() {
            None
        } else {
            self.notice.as_deref().or(self.scan_error.as_deref())
        }
    }

    pub fn draw(&mut self, frame: &mut Frame, area: Rect, focused: bool) -> Option<Rect> {
        self.list_hit.area = Rect::default();
        self.detail_area = Rect::default();
        if self.detail.is_some() {
            self.detail_area = area;
            return self.draw_detail(frame, area, focused);
        }
        if self.rows.is_empty() {
            let message = self
                .scan_error
                .as_deref()
                .map_or_else(|| "Not a Git repository".into(), display_text);
            frame.render_widget(Paragraph::new(message).wrap(Wrap { trim: true }), area);
            return None;
        }
        self.draw_list(frame, area, focused);
        None
    }

    fn draw_list(&mut self, frame: &mut Frame, area: Rect, focused: bool) {
        let width = usize::from(area.width);
        let offset = self.list_hit.offset(area, self.rows.len(), &self.list);
        *self.list.offset_mut() = offset;
        let capacity = usize::from(area.height);
        let selected = self.list.selected();
        let items: Vec<_> = self
            .rows
            .iter()
            .enumerate()
            .skip(offset)
            .take(capacity)
            .map(|(index, &entry)| {
                let selected = selected == Some(index);
                let line = match entry {
                    ListRow::Header(group) => Line::styled(
                        self.section_title(group, width),
                        Style::new()
                            .fg(if selected {
                                theme::SELECTED_ROW_TEXT
                            } else {
                                theme::CYAN
                            })
                            .bold(),
                    ),
                    ListRow::Empty(group) => {
                        let text = match group {
                            Group::Unstaged => "  No unstaged changes",
                            Group::Untracked => "  No untracked files",
                            Group::Commit if self.commit.is_none() => "  No commits yet",
                            Group::Commit => "  No files changed in this commit",
                            Group::Staged => "  No staged changes",
                        };
                        Line::styled(text, Style::new().fg(theme::MUTED))
                    }
                    ListRow::File(group, index) => {
                        Self::file_line(&self.group_changes(group)[index], width, selected)
                    }
                };
                ListItem::new(line)
            })
            .collect();
        let local = selected
            .and_then(|row| row.checked_sub(offset))
            .filter(|&row| row < capacity);
        frame.render_stateful_widget(
            List::new(items).highlight_style(theme::list_selection(focused)),
            area,
            &mut ListState::default().with_selected(local),
        );
    }

    fn file_line(change: &Change, width: usize, selected: bool) -> Line<'static> {
        let stats = match change.stats {
            Stats::Lines { added, removed } => vec![
                Span::styled(format!("+{added}"), Style::new().fg(theme::GREEN)),
                Span::raw(" "),
                Span::styled(format!("-{removed}"), Style::new().fg(theme::RED)),
            ],
            Stats::Binary => vec![Span::styled("bin", Style::new().fg(theme::MUTED))],
            Stats::Unknown => Vec::new(),
        };
        let stats_width = stats.iter().map(Span::width).sum::<usize>();
        let Some(available) = width.checked_sub(2 + stats_width) else {
            return Line::from(stats).right_aligned();
        };
        let badge = match change.group {
            Group::Staged => theme::GREEN,
            Group::Unstaged => theme::AMBER,
            Group::Untracked => theme::CYAN,
            Group::Commit => theme::BLUE,
        };
        let mut path = display_text(&change.path.to_string_lossy());
        let budget = available.saturating_sub(usize::from(!stats.is_empty()));
        if let Some(original) = &change.original {
            let rename = format!("{path} ← {}", display_text(&original.to_string_lossy()));
            if rename.width() <= budget {
                path = rename;
            }
        }
        let path = theme::elide_left(&path, budget);
        let padding = available - path.width();
        let mut spans = vec![
            Span::styled(format!("{} ", change.badge), Style::new().fg(badge).bold()),
            Span::styled(
                path,
                if selected {
                    Style::new().fg(theme::SELECTED_ROW_TEXT).bold()
                } else {
                    Style::default()
                },
            ),
        ];
        if !stats.is_empty() {
            spans.push(Span::raw(" ".repeat(padding)));
            spans.extend(stats);
        }
        Line::from(spans)
    }

    fn section_title(&self, group: Group, width: usize) -> String {
        let collapsed = self.collapsed.contains(&group);
        let icon = if collapsed { '▸' } else { '▾' };
        let suffix = if collapsed {
            format!(" ({})", self.group_changes(group).len())
        } else {
            String::new()
        };
        let remaining = width.saturating_sub(suffix.width());
        let text = match group {
            Group::Staged => format!("{icon} Staged"),
            Group::Unstaged => format!("{icon} Unstaged"),
            Group::Untracked => format!("{icon} Untracked"),
            Group::Commit if self.commit.is_none() => format!("{icon} Commit"),
            Group::Commit => {
                let commit = self.commit.as_ref().unwrap();
                let revision = git::commit_revision(self.commit_depth);
                let heading = format!("{icon} Commit · {revision}");
                let with_hash = format!("{heading} · {}", commit.short_hash);
                if with_hash.width() <= remaining {
                    with_hash
                } else if heading.width() <= remaining {
                    heading
                } else {
                    // In very little space, keep the revision and count before the section name.
                    return format!("{revision}{suffix}");
                }
            }
        };
        if collapsed && remaining <= 1 {
            return suffix.trim_start().to_owned();
        }
        let prefix = theme::wrap_text(&text, remaining, 1)
            .into_iter()
            .next()
            .unwrap_or_default();
        format!("{prefix}{suffix}")
    }

    fn draw_detail(&mut self, frame: &mut Frame, area: Rect, focused: bool) -> Option<Rect> {
        if area.is_empty() {
            return None;
        }
        match &mut self.detail {
            Some(Detail::Image(preview)) => preview.draw_content(frame, area, focused),
            Some(Detail::Patch(diff)) => {
                self.scroll
                    .draw(frame, area, diff, focused && !self.scroll.search.editing);
                None
            }
            Some(Detail::Message(message)) => {
                frame.render_widget(
                    Paragraph::new(display_text(message)).wrap(Wrap { trim: true }),
                    area,
                );
                None
            }
            None => None,
        }
    }
}

enum Visual {
    Characters(usize, usize),
    Lines(usize),
    Block(usize, Range<usize>),
}

#[derive(Default)]
struct DiffScroll {
    top: usize,
    cursor: usize,
    column: usize,
    desired_cell: Option<usize>,
    visual: Option<Visual>,
    left: u16,
    area: Rect,
    numbers: LineNumbers,
    drag: Option<mouse::Drag>,
    open_on_release: bool,
    search: Search,
    pending_g: bool,
}

impl DiffScroll {
    fn new(diff: &Diff) -> Self {
        let cursor = diff
            .hunks
            .first()
            .and_then(|hunk| {
                diff.lines[hunk.lines.clone()]
                    .iter()
                    .position(|line| matches!(line.kind, LineKind::Added | LineKind::Removed))
                    .map(|offset| hunk.lines.start + offset)
            })
            .unwrap_or(0);
        Self {
            cursor,
            numbers: LineNumbers::new(diff),
            ..Self::default()
        }
    }

    fn page(&self) -> usize {
        usize::from(self.area.height).max(1)
    }

    fn follow_cursor(&mut self, count: usize) {
        self.top = self
            .top
            .min(self.cursor)
            .max((self.cursor + 1).saturating_sub(self.page()))
            .min(count.saturating_sub(self.page()));
    }

    fn cancel_click(&mut self) {
        self.drag = None;
        self.open_on_release = false;
    }

    fn row_at(&self, at: Position) -> Option<usize> {
        self.area
            .contains(at)
            .then(|| self.top + usize::from(at.y - self.area.y))
    }

    fn gutter(&self, line: &DiffLine) -> u16 {
        if line.kind == LineKind::Metadata {
            0
        } else {
            self.numbers
                .width(self.area.width < theme::NARROW_WIDTH)
                .min(self.area.width.saturating_sub(1))
        }
    }

    fn set_column(&mut self, line: &DiffLine, column: usize) {
        let last = diff_content(line).graphemes(true).count().saturating_sub(1);
        self.column = column.min(last);
        self.desired_cell = None;
    }

    fn keep_column_visible(&mut self, line: &DiffLine) {
        let width = usize::from(self.area.width.saturating_sub(self.gutter(line)));
        if width == 0 {
            return;
        }
        let prefix = diff_prefix(line);
        let cells = grapheme_cells(diff_content(line), self.column);
        let start = prefix + cells.start;
        let end = prefix + cells.end;
        let left = usize::from(self.left);
        self.left = start
            .min(left.max(end.saturating_sub(width)))
            .min(u16::MAX as usize) as u16;
    }

    fn char_selection(&self, row: usize) -> Option<Range<usize>> {
        let Visual::Characters(anchor_row, anchor_col) = *self.visual.as_ref()? else {
            return None;
        };
        let anchor = (anchor_row, anchor_col);
        let cursor = (self.cursor, self.column);
        let (first, last) = (anchor.min(cursor), anchor.max(cursor));
        (first.0..=last.0).contains(&row).then(|| {
            let start = if row == first.0 { first.1 } else { 0 };
            let end = if row == last.0 {
                last.1 + 1
            } else {
                usize::MAX
            };
            start..end
        })
    }

    fn block_selection(&self, line: &DiffLine, row: usize) -> Option<Range<usize>> {
        let Visual::Block(anchor_row, anchor) = self.visual.as_ref()? else {
            return None;
        };
        if !((*anchor_row).min(self.cursor)..=(*anchor_row).max(self.cursor)).contains(&row) {
            return None;
        }
        let cells = grapheme_cells(diff_content(line), self.column);
        Some(anchor.start.min(cells.start)..anchor.end.max(cells.end))
    }

    fn visual_text(&self, diff: &Diff) -> Option<String> {
        let anchor = match self.visual.as_ref()? {
            Visual::Characters(row, _) | Visual::Lines(row) | Visual::Block(row, _) => *row,
        };
        let cursor_line = diff.lines.get(self.cursor)?;
        let linewise = matches!(self.visual, Some(Visual::Lines(_)));
        let mut text = String::new();
        let start = anchor.min(self.cursor);
        let end = anchor.max(self.cursor);
        for (offset, line) in diff.lines[start..=end].iter().enumerate() {
            if offset != 0 {
                text.push('\n');
            }
            let row = start + offset;
            let line = diff_content(line);
            if let Some(columns) = self.char_selection(row) {
                text.extend(line.graphemes(true).skip(columns.start).take(columns.len()));
            } else if let Some(cells) = self.block_selection(cursor_line, row) {
                text.push_str(&block_row(line, &cells));
            } else {
                text.push_str(line);
            }
        }
        if linewise {
            text.push('\n');
        }
        Some(text)
    }

    fn mouse(&mut self, action: mouse::Action, at: Position, diff: &Diff) {
        let count = diff.lines.len();
        match action {
            mouse::Action::Click => {
                self.drag = Some(mouse::Drag::new(at, self.left));
                if let Some(index) = self.row_at(at).filter(|&index| index < count) {
                    self.open_on_release = index == self.cursor && self.visual.is_none();
                    self.cursor = index;
                    let line = &diff.lines[index];
                    let cell = usize::from(at.x.saturating_sub(self.area.x + self.gutter(line)))
                        + usize::from(self.left);
                    self.set_column(
                        line,
                        column_at_cell(diff_content(line), cell.saturating_sub(diff_prefix(line))),
                    );
                }
            }
            mouse::Action::ScrollHorizontal(delta) => {
                self.left = self.left.saturating_add_signed(delta)
            }
            mouse::Action::Scroll(delta) => {
                self.open_on_release = false;
                self.top = self
                    .top
                    .saturating_add_signed(delta)
                    .min(count.saturating_sub(self.page()));
            }
            _ => {}
        }
    }

    fn handle_search(&mut self, key: KeyEvent, diff: &Diff) -> bool {
        match self.search.handle_key(key, self.cursor) {
            search::Action::Unhandled => return false,
            search::Action::Rebuild => self.search.rebuild(diff.lines.iter().map(diff_text)),
            search::Action::Jump => {}
            search::Action::Consumed => return true,
        }
        if let Some((row, byte)) = self.search.active_match() {
            self.cursor = row;
            self.cancel_click();
            self.follow_cursor(diff.lines.len());
            let line = &diff.lines[row];
            let rendered = diff_text(line);
            let cell = rendered[..byte].width();
            let column = column_at_cell(diff_content(line), cell.saturating_sub(diff_prefix(line)));
            self.set_column(line, column);
            self.left =
                self.search
                    .horizontal(&rendered, self.left, self.area.width - self.gutter(line));
            self.keep_column_visible(line);
        }
        true
    }

    fn handle_key(&mut self, key: KeyEvent, diff: &Diff) {
        let Some(line) = diff.lines.get(self.cursor) else {
            return;
        };
        if key.kind == KeyEventKind::Release {
            return;
        }
        let count = diff.lines.len();
        let last = count - 1;
        let half = (self.page() / 2).max(1);
        let repeated_g = std::mem::take(&mut self.pending_g);
        let control = key.modifiers == KeyModifiers::CONTROL;
        let code = match key.code {
            KeyCode::Char(ch) if key.modifiers == KeyModifiers::SHIFT => {
                KeyCode::Char(ch.to_ascii_uppercase())
            }
            code => code,
        };
        let vertical = match (code, control) {
            (KeyCode::Char('d'), true) => {
                self.top += half;
                Some(self.cursor.saturating_add(half).min(last))
            }
            (KeyCode::Char('u'), true) => {
                self.top = self.top.saturating_sub(half);
                Some(self.cursor.saturating_sub(half))
            }
            (KeyCode::Up | KeyCode::Char('k'), false) => Some(self.cursor.saturating_sub(1)),
            (KeyCode::Down | KeyCode::Char('j'), false) => Some((self.cursor + 1).min(last)),
            _ => None,
        };
        if let Some(row) = vertical {
            let cell = self
                .desired_cell
                .unwrap_or_else(|| grapheme_cells(diff_content(line), self.column).start);
            self.cursor = row;
            self.set_column(
                &diff.lines[row],
                column_at_cell(diff_content(&diff.lines[row]), cell),
            );
            self.desired_cell = Some(cell);
        } else {
            match (code, control) {
                (KeyCode::Left | KeyCode::Char('h'), false) => {
                    self.set_column(line, self.column.saturating_sub(1))
                }
                (KeyCode::Right | KeyCode::Char('l'), false) => {
                    self.set_column(line, self.column + 1)
                }
                (KeyCode::Char('0'), false) => self.set_column(line, 0),
                (KeyCode::Char('^'), false) => {
                    let first = diff_content(line)
                        .graphemes(true)
                        .position(|glyph| !glyph.chars().all(char::is_whitespace))
                        .unwrap_or(0);
                    self.set_column(line, first);
                }
                (KeyCode::Char('$'), false) => self.set_column(line, usize::MAX),
                (KeyCode::Char(motion @ ('w' | 'b' | 'e' | 'W' | 'B' | 'E')), false) => {
                    let (row, column) =
                        word_target(motion, self.cursor, self.column, count, |row| {
                            Cow::Borrowed(diff_content(&diff.lines[row]))
                        });
                    self.cursor = row;
                    self.set_column(&diff.lines[row], column);
                }
                (KeyCode::Char('g'), false) if key.kind == KeyEventKind::Press => {
                    if !repeated_g {
                        self.pending_g = true;
                        return;
                    }
                    self.cursor = 0;
                    self.set_column(&diff.lines[0], 0);
                }
                (KeyCode::Home, false) => {
                    self.cursor = 0;
                    self.set_column(&diff.lines[0], 0);
                }
                (KeyCode::Char('G') | KeyCode::End, false) => {
                    self.cursor = last;
                    self.set_column(&diff.lines[last], 0);
                }
                (KeyCode::Char('v' | 'V'), _) if key.kind == KeyEventKind::Press => {
                    self.visual = match (code, control, self.visual.take()) {
                        (KeyCode::Char('v'), true, Some(Visual::Block(..)))
                        | (KeyCode::Char('v'), false, Some(Visual::Characters(..)))
                        | (KeyCode::Char('V'), false, Some(Visual::Lines(_))) => None,
                        (KeyCode::Char('v'), true, _) => Some(Visual::Block(
                            self.cursor,
                            grapheme_cells(diff_content(line), self.column),
                        )),
                        (KeyCode::Char('V'), false, _) => Some(Visual::Lines(self.cursor)),
                        _ => Some(Visual::Characters(self.cursor, self.column)),
                    };
                }
                _ => return,
            }
        }
        self.cancel_click();
        self.follow_cursor(count);
        self.keep_column_visible(&diff.lines[self.cursor]);
    }

    fn jump(&mut self, diff: &Diff, forward: bool) {
        let index = if forward {
            Some(
                diff.hunks
                    .partition_point(|hunk| hunk.lines.start <= self.cursor),
            )
        } else {
            diff.hunks
                .partition_point(|hunk| hunk.lines.start < self.cursor)
                .checked_sub(1)
        };
        if let Some(hunk) = index.and_then(|index| diff.hunks.get(index)) {
            self.cursor = hunk.lines.start;
            self.set_column(&diff.lines[self.cursor], 0);
            self.left = 0;
            self.cancel_click();
            self.follow_cursor(diff.lines.len());
        }
    }

    fn target_row(&self, diff: &Diff) -> Option<usize> {
        let line = diff.lines.get(self.cursor)?;
        if let Some(row) = line.new {
            return Some(row);
        }
        if line.kind == LineKind::Metadata {
            return Some(1);
        }
        let index = diff
            .hunks
            .partition_point(|hunk| hunk.lines.end <= self.cursor);
        let Some(hunk) = diff
            .hunks
            .get(index)
            .filter(|hunk| hunk.lines.contains(&self.cursor))
        else {
            return Some(1);
        };
        let row = if line.kind == LineKind::Removed {
            diff.lines[self.cursor + 1..hunk.lines.end]
                .iter()
                .chain(diff.lines[hunk.lines.start..self.cursor].iter().rev())
                .find_map(|line| line.new)
                .unwrap_or(hunk.new_start)
        } else {
            hunk.new_start
        };
        Some(row.max(1))
    }

    fn draw(&mut self, frame: &mut Frame, area: Rect, diff: &Diff, focused: bool) {
        if area.is_empty() {
            self.area = Rect::default();
            return;
        }
        let follow =
            self.area.is_empty() || (self.top..self.top + self.page()).contains(&self.cursor);
        self.area = area;
        if follow {
            self.follow_cursor(diff.lines.len());
        } else {
            self.top = self.top.min(diff.lines.len().saturating_sub(self.page()));
        }
        let narrow = area.width < theme::NARROW_WIDTH;
        for (offset, line) in diff
            .lines
            .iter()
            .skip(self.top)
            .take(self.page())
            .enumerate()
        {
            let row = Rect::new(area.x, area.y + offset as u16, area.width, 1);
            let index = self.top + offset;
            let color = match line.kind {
                LineKind::Added => theme::GREEN,
                LineKind::Removed => theme::RED,
                LineKind::Hunk => theme::CYAN,
                LineKind::Metadata => theme::MUTED,
                LineKind::Context => theme::TEXT,
            };
            let gutter = self.gutter(line);
            if gutter > 0 {
                frame.render_widget(
                    self.numbers.label(line, narrow),
                    Rect {
                        width: gutter,
                        ..row
                    },
                );
            }
            let mut text = Line::styled(diff_text(line), Style::new().fg(color));
            self.search.highlight(index, &mut text);
            let body = Rect::new(row.x + gutter, row.y, row.width - gutter, 1);
            frame.render_widget(Paragraph::new(text).scroll((0, self.left)), body);
            let content = diff_content(line);
            let selection = match self.visual {
                Some(Visual::Lines(anchor))
                    if (anchor.min(self.cursor)..=anchor.max(self.cursor)).contains(&index) =>
                {
                    Some(0..content.graphemes(true).count())
                }
                _ => self.char_selection(index),
            };
            let selection = selection
                .and_then(|columns| {
                    let end = columns.end.min(content.graphemes(true).count());
                    (columns.start < end).then(|| {
                        grapheme_cells(content, columns.start).start
                            ..grapheme_cells(content, end - 1).end
                    })
                })
                .or_else(|| {
                    self.block_selection(&diff.lines[self.cursor], index)
                        .map(|cells| {
                            cells.start..cells.end.min(grapheme_cells(content, usize::MAX).start)
                        })
                });
            if let Some(cells) = selection {
                self.paint_cells(frame, body, line, cells, theme::TEXT_SELECTION);
            }
            if focused && index == self.cursor {
                let caret = diff_prefix(line) + grapheme_cells(content, self.column).start;
                if let Some(column) = caret
                    .checked_sub(usize::from(self.left))
                    .filter(|&x| x < usize::from(body.width))
                {
                    frame.set_cursor_position((body.x + column as u16, body.y));
                }
            }
        }
    }

    fn paint_cells(
        &self,
        frame: &mut Frame,
        body: Rect,
        line: &DiffLine,
        cells: Range<usize>,
        style: Style,
    ) {
        let prefix = diff_prefix(line);
        let left = usize::from(self.left);
        let project = |cell: usize| {
            (prefix + cell)
                .saturating_sub(left)
                .min(usize::from(body.width)) as u16
        };
        let start = project(cells.start);
        let end = project(cells.end);
        if start < end {
            frame
                .buffer_mut()
                .set_style(Rect::new(body.x + start, body.y, end - start, 1), style);
        }
    }
}

fn diff_prefix(line: &DiffLine) -> usize {
    usize::from(match line.kind {
        LineKind::Added => line.text.starts_with('+'),
        LineKind::Removed => line.text.starts_with('-'),
        LineKind::Context => line.text.starts_with(' '),
        LineKind::Metadata | LineKind::Hunk => false,
    })
}

fn diff_content(line: &DiffLine) -> &str {
    line.text[diff_prefix(line)..].trim_end_matches('\r')
}

fn diff_text(line: &DiffLine) -> Cow<'_, str> {
    let text = line.text.trim_end_matches('\r');
    if text.contains(char::is_control) {
        Cow::Owned(display_text(&text.replace('\t', "    ")))
    } else {
        Cow::Borrowed(text)
    }
}

#[derive(Default)]
struct LineNumbers {
    old: usize,
    new: usize,
    compact: usize,
}

impl LineNumbers {
    fn new(diff: &Diff) -> Self {
        let digits = |max: Option<usize>| max.map_or(1, |value| value.to_string().len());
        Self {
            old: digits(diff.lines.iter().filter_map(|line| line.old).max()),
            new: digits(diff.lines.iter().filter_map(|line| line.new).max()),
            compact: digits(
                diff.lines
                    .iter()
                    .filter_map(|line| line.new.or(line.old))
                    .max(),
            ),
        }
    }

    fn width(&self, narrow: bool) -> u16 {
        if narrow {
            (self.compact + 1) as u16
        } else {
            (self.old + self.new + 2) as u16
        }
    }

    fn label(&self, line: &DiffLine, narrow: bool) -> Line<'static> {
        let number = |value: Option<usize>, width| {
            let digits = value.map_or_else(String::new, |number| number.to_string());
            let style = Style::new().fg(theme::MUTED);
            Span::styled(format!("{digits:>width$}"), style)
        };
        if narrow {
            Line::from(vec![
                number(line.new.or(line.old), self.compact),
                Span::raw(" "),
            ])
        } else {
            Line::from(vec![
                number(line.old, self.old),
                Span::raw(" "),
                number(line.new, self.new),
                Span::raw(" "),
            ])
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path, process::Command};

    use ratatui::{Terminal, backend::TestBackend};

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn git(root: &Path, args: &[&str]) {
        let result = Command::new("git")
            .current_dir(root)
            .args([
                "-c",
                "user.name=Herdr Lens",
                "-c",
                "user.email=herdr-lens@example.org",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.autocrlf=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    fn screen(terminal: &Terminal<TestBackend>, text: &str) -> bool {
        let buffer = terminal.backend().buffer();
        buffer
            .content()
            .chunks(usize::from(buffer.area.width))
            .any(|row| {
                row.iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
                    .contains(text)
            })
    }

    #[test]
    fn diff_mouse_scrolls_horizontally_and_releases_pan_outside_the_panel() {
        use crossterm::event::{MouseButton::Left, MouseEventKind::*};

        let directory = tempfile::tempdir().unwrap();
        git(directory.path(), &["init", "-q"]);
        fs::write(
            directory.path().join("code.rs"),
            "abcdefghijklmnopqrstuvwxyz\n",
        )
        .unwrap();
        let mut view = GitView::new(&SessionContext {
            git_root: Some(directory.path().into()),
            ..SessionContext::default()
        });
        view.handle_key(key(KeyCode::Enter));
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        terminal
            .draw(|frame| {
                view.draw(frame, frame.area(), true);
            })
            .unwrap();

        let mouse = |view: &mut GitView, kind, column, row| {
            let (action, at) = mouse::Action::from_event(crossterm::event::MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
            .unwrap();
            view.mouse(action, at);
        };
        mouse(&mut view, ScrollRight, 75, 4);
        assert_eq!(view.scroll.left, 4);
        mouse(&mut view, ScrollLeft, 75, 4);
        assert_eq!(view.scroll.left, 0);
        mouse(&mut view, ScrollRight, 75, 4);
        mouse(&mut view, Down(Left), 75, 4);
        mouse(&mut view, Drag(Left), 72, 4);
        assert_eq!(view.scroll.left, 7);
        mouse(&mut view, Drag(Left), 77, 5);
        assert_eq!(view.scroll.left, 2);
        mouse(&mut view, Up(Left), 4, 11);
        assert!(view.scroll.drag.is_none());
        mouse(&mut view, Drag(Left), 68, 4);
        assert_eq!(view.scroll.left, 2);

        mouse(&mut view, Down(Left), 75, 4);
        mouse(&mut view, Drag(Left), 75, 5);
        mouse(&mut view, Drag(Left), 68, 4);
        assert_eq!(view.scroll.left, 2);
    }

    #[test]
    fn diff_and_message_fill_the_page_without_a_card() {
        let mut view = GitView::new(&SessionContext::default());
        let patch = Detail::Patch(Diff {
            lines: vec![DiffLine {
                kind: LineKind::Added,
                old: None,
                new: Some(1),
                text: "+sample".into(),
            }],
            hunks: Vec::new(),
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        for (detail, text) in [
            (patch, "+sample"),
            (Detail::Message("sample message".into()), "sample message"),
        ] {
            view.detail = Some(detail);
            terminal
                .draw(|frame| {
                    view.draw(frame, frame.area(), true);
                })
                .unwrap();
            assert!(screen(&terminal, text));
            assert_eq!(view.detail_area, Rect::new(0, 0, 80, 8));
            assert_eq!(
                terminal.backend().buffer()[(0, 7)].bg,
                ratatui::style::Color::Reset
            );
        }
    }

    #[test]
    fn diff_gutter_fits_actual_line_numbers_and_styling() {
        let diff = Diff {
            lines: vec![
                DiffLine {
                    kind: LineKind::Metadata,
                    old: None,
                    new: None,
                    text: "diff --git a/file b/file".into(),
                },
                DiffLine {
                    kind: LineKind::Context,
                    old: Some(38),
                    new: Some(45),
                    text: " context".into(),
                },
                DiffLine {
                    kind: LineKind::Removed,
                    old: Some(39),
                    new: None,
                    text: "-removed".into(),
                },
                DiffLine {
                    kind: LineKind::Added,
                    old: None,
                    new: Some(46),
                    text: "+added".into(),
                },
            ],
            hunks: Vec::new(),
        };
        for (width, gutter, context) in [(80, 6, "38 45  context"), (50, 3, "45  context")] {
            let mut terminal = Terminal::new(TestBackend::new(width, 6)).unwrap();
            let mut scroll = DiffScroll::new(&diff);
            scroll.cursor = 1;
            terminal
                .draw(|frame| scroll.draw(frame, frame.area(), &diff, true))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let row: String = (0..width).map(|x| buffer[(x, 1)].symbol()).collect();
            assert!(row.starts_with(context));
            assert_eq!(buffer[(0, 0)].symbol(), "d");
            assert_eq!(buffer[(gutter, 2)].symbol(), "-");
            if width == 50 {
                assert_eq!(buffer[(0, 2)].symbol(), "3");
                assert_eq!(buffer[(1, 2)].symbol(), "9");
            }
            assert_eq!(buffer[(0, 1)].fg, theme::MUTED);
            assert_eq!(buffer[(width - 1, 1)].bg, ratatui::style::Color::Reset);
            assert_eq!(
                terminal.get_cursor_position().unwrap(),
                Position::new(gutter + 1, 1)
            );
        }
    }

    #[test]
    fn diff_selects_and_copies_source_text_without_gutters_or_patch_markers() {
        let diff = Diff {
            lines: vec![
                DiffLine {
                    kind: LineKind::Added,
                    old: None,
                    new: Some(1),
                    text: "+alpha 中文 cafe\u{301} tail".into(),
                },
                DiffLine {
                    kind: LineKind::Context,
                    old: Some(1),
                    new: Some(2),
                    text: " \tkeep spaces".into(),
                },
            ],
            hunks: vec![],
        };
        let mut scroll = DiffScroll::new(&diff);
        let mut terminal = Terminal::new(TestBackend::new(12, 4)).unwrap();
        terminal
            .draw(|frame| scroll.draw(frame, frame.area(), &diff, true))
            .unwrap();
        for ch in ['w', 'v', 'e'] {
            scroll.handle_key(key(KeyCode::Char(ch)), &diff);
        }
        assert_eq!(scroll.visual_text(&diff).as_deref(), Some("中文"));
        assert!(scroll.left > 0);
        terminal
            .draw(|frame| scroll.draw(frame, frame.area(), &diff, true))
            .unwrap();
        let cursor = terminal.get_cursor_position().unwrap();
        let cell = &terminal.backend().buffer()[(cursor.x, cursor.y)];
        assert_eq!(cell.symbol(), "文");
        assert_eq!(cell.bg, theme::TEXT_SELECTION_BACKGROUND);
        assert_eq!(cell.fg, theme::GREEN);

        scroll.handle_key(key(KeyCode::Char('V')), &diff);
        scroll.handle_key(key(KeyCode::Char('j')), &diff);
        assert_eq!(
            scroll.visual_text(&diff).as_deref(),
            Some("alpha 中文 cafe\u{301} tail\n\tkeep spaces\n")
        );
        scroll.handle_key(key(KeyCode::Char('V')), &diff);
        assert_eq!(scroll.visual_text(&diff), None);

        scroll.handle_key(key(KeyCode::Home), &diff);
        scroll.handle_key(
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            &diff,
        );
        scroll.handle_key(key(KeyCode::Char('l')), &diff);
        assert_eq!(scroll.visual_text(&diff).as_deref(), Some("al"));
    }

    #[test]
    fn diff_cursor_follows_keys_and_resolves_deletion_fallbacks_within_the_hunk() {
        let diff = Diff {
            lines: vec![
                DiffLine {
                    kind: LineKind::Hunk,
                    old: None,
                    new: None,
                    text: "@@".into(),
                },
                DiffLine {
                    kind: LineKind::Context,
                    old: Some(40),
                    new: Some(43),
                    text: " context".into(),
                },
                DiffLine {
                    kind: LineKind::Removed,
                    old: Some(41),
                    new: None,
                    text: "-removed".into(),
                },
                DiffLine {
                    kind: LineKind::Hunk,
                    old: None,
                    new: None,
                    text: "@@".into(),
                },
                DiffLine {
                    kind: LineKind::Removed,
                    old: Some(60),
                    new: None,
                    text: "-removed".into(),
                },
            ],
            hunks: vec![
                git::Hunk {
                    lines: 0..3,
                    new_start: 43,
                },
                git::Hunk {
                    lines: 3..5,
                    new_start: 61,
                },
            ],
        };
        let mut scroll = DiffScroll::new(&diff);
        scroll.area = Rect::new(0, 0, 80, 2);
        assert_eq!(scroll.target_row(&diff), Some(43));
        scroll.handle_key(key(KeyCode::Char('j')), &diff);
        assert_eq!((scroll.cursor, scroll.top), (3, 2));
        scroll.handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &diff,
        );
        assert_eq!((scroll.cursor, scroll.top), (4, 3));
        assert_eq!(scroll.target_row(&diff), Some(61));
        scroll.handle_key(
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            &diff,
        );
        assert_eq!((scroll.cursor, scroll.top), (3, 2));
        scroll.handle_key(key(KeyCode::Char('g')), &diff);
        assert_eq!(scroll.cursor, 3);
        scroll.handle_key(key(KeyCode::Char('g')), &diff);
        assert_eq!((scroll.cursor, scroll.top), (0, 0));
        scroll.handle_key(key(KeyCode::Char('G')), &diff);
        assert_eq!((scroll.cursor, scroll.top), (4, 3));
    }

    #[test]
    fn renders_non_repo_and_keeps_empty_repository_sections_visible() {
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        let draw = |terminal: &mut Terminal<TestBackend>, view: &mut GitView| {
            terminal
                .draw(|frame| {
                    view.draw(frame, frame.area(), true);
                })
                .unwrap();
        };
        let mut view = GitView::new(&SessionContext::default());
        draw(&mut terminal, &mut view);
        assert!(screen(&terminal, "Not a Git repository"));
        assert!(!screen(&terminal, "Unstaged"));

        let directory = tempfile::tempdir().unwrap();
        git(directory.path(), &["init", "-q"]);
        let context = SessionContext {
            git_root: Some(directory.path().into()),
            ..SessionContext::default()
        };
        view.refresh(&context);
        draw(&mut terminal, &mut view);
        assert!(!screen(&terminal, "Changes · Working tree clean"));
        for title in ["▾ Unstaged", "▾ Untracked", "▾ Commit"] {
            assert!(screen(&terminal, title), "{title}");
        }
        let hints = [
            (1, "No unstaged changes"),
            (3, "No untracked files"),
            (5, "No commits yet"),
        ];
        let buffer = terminal.backend().buffer();
        for (y, hint) in hints {
            let x = 2; // Hint indentation.
            let text: String = (x..x + hint.len() as u16)
                .map(|x| buffer[(x, y)].symbol())
                .collect();
            assert_eq!(text, hint);
            assert_eq!(buffer[(x, y)].fg, theme::MUTED);
        }
        assert!(matches!(
            view.selected_row(),
            Some(ListRow::Header(Group::Unstaged))
        ));
        view.handle_key(key(KeyCode::Down));
        assert!(matches!(
            view.selected_row(),
            Some(ListRow::Header(Group::Untracked))
        ));
        for (y, _) in hints {
            assert!(!view.mouse(mouse::Action::Click, Position::new(5, y)));
            assert!(matches!(
                view.selected_row(),
                Some(ListRow::Header(Group::Untracked))
            ));
        }
        view.handle_key(key(KeyCode::Down));
        assert!(matches!(
            view.selected_row(),
            Some(ListRow::Header(Group::Commit))
        ));
        view.handle_key(key(KeyCode::Up));
        view.handle_key(key(KeyCode::Up));
        for group in [Group::Unstaged, Group::Untracked, Group::Commit] {
            assert!(
                matches!(view.selected_row(), Some(ListRow::Header(current)) if current == group)
            );
            view.handle_key(key(KeyCode::Char('h')));
            view.handle_key(key(KeyCode::Down));
        }
        draw(&mut terminal, &mut view);
        for title in ["▸ Unstaged (0)", "▸ Untracked (0)", "▸ Commit (0)"] {
            assert!(screen(&terminal, title), "{title}");
        }
        for (_, hint) in hints {
            assert!(!screen(&terminal, hint), "{hint}");
        }
        view.mouse(mouse::Action::Click, Position::new(5, 2));
        draw(&mut terminal, &mut view);
        assert!(screen(&terminal, "No commits yet"));
        assert!(view.detail.is_none());
    }

    #[test]
    fn clean_repository_keeps_worktree_sections_visible_and_selects_commit_file() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "-q"]);
        fs::write(root.join("code.rs"), "root content\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "first commit"]);
        git(root, &["commit", "--allow-empty", "-qm", "empty commit"]);
        let mut view = GitView::new(&SessionContext {
            git_root: Some(root.into()),
            ..SessionContext::default()
        });
        let mut terminal = Terminal::new(TestBackend::new(50, 14)).unwrap();
        let draw = |terminal: &mut Terminal<TestBackend>, view: &mut GitView| {
            terminal
                .draw(|frame| {
                    view.draw(frame, frame.area(), true);
                })
                .unwrap();
        };
        draw(&mut terminal, &mut view);
        for text in [
            "▾ Unstaged",
            "No unstaged changes",
            "▾ Untracked",
            "No untracked files",
            "▾ Commit · HEAD",
            "No files changed in this commit",
        ] {
            assert!(screen(&terminal, text), "{text}");
        }
        view.handle_key(key(KeyCode::Down));
        view.handle_key(key(KeyCode::Down));
        view.handle_key(key(KeyCode::Char('h')));
        draw(&mut terminal, &mut view);
        let rows = terminal
            .backend()
            .buffer()
            .content()
            .chunks(50)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>());
        assert!(
            rows.into_iter()
                .any(|row| row.contains("▸ Commit · HEAD") && row.trim_end().ends_with("(0)"))
        );

        fs::write(root.join("code.rs"), "latest content\n").unwrap();
        git(root, &["commit", "-qam", "latest commit"]);
        let mut view = GitView::new(&SessionContext {
            git_root: Some(root.into()),
            ..SessionContext::default()
        });
        assert_eq!(view.selected().unwrap().path, PathBuf::from("code.rs"));
        assert_eq!(view.selected().unwrap().group, Group::Commit);
        let mut wide = Terminal::new(TestBackend::new(100, 14)).unwrap();
        draw(&mut wide, &mut view);
        for text in [
            "No unstaged changes",
            "No untracked files",
            "▾ Commit · HEAD",
            "code.rs",
        ] {
            assert!(screen(&wide, text), "{text}");
        }
    }

    #[test]
    fn browses_commits_from_headers_and_files_and_keeps_hunks_in_fullscreen() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let file = root.join("code.rs");
        git(root, &["init", "-q"]);
        let original: String = (1..=40).map(|line| format!("// old {line}\n")).collect();
        fs::write(&file, &original).unwrap();
        fs::write(root.join("gone.rs"), "root only\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "root revision"]);
        let middle = original.replace("// old 20\n", "middle line\n");
        fs::write(&file, &middle).unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "middle revision"]);
        fs::write(
            &file,
            middle
                .replace("// old 3\n", "new beginning\n")
                .replace("// old 35\n", "new ending\n"),
        )
        .unwrap();
        git(root, &["rm", "gone.rs"]);
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "latest revision"]);
        let mut view = GitView::new(&SessionContext {
            git_root: Some(root.into()),
            ..SessionContext::default()
        });
        let mut terminal = Terminal::new(TestBackend::new(140, 15)).unwrap();
        let draw = |terminal: &mut Terminal<TestBackend>, view: &mut GitView| {
            terminal
                .draw(|frame| {
                    view.draw(frame, frame.area(), true);
                })
                .unwrap();
        };
        draw(&mut terminal, &mut view);
        assert!(screen(&terminal, "▾ Commit · HEAD ·"));
        assert!(!screen(&terminal, "latest revision"));
        assert!(screen(&terminal, "code.rs"));
        assert!(!screen(&terminal, "+new beginning"));
        assert!(matches!(
            view.menu_context(),
            super::super::menu::Context::GitList { history: true, .. }
        ));
        view.handle_key(key(KeyCode::Char(']')));
        assert_eq!(view.status(), Some("Already at HEAD."));

        view.handle_key(key(KeyCode::Char('[')));
        draw(&mut terminal, &mut view);
        assert!(screen(&terminal, "▾ Commit · HEAD~1 ·"));
        assert!(!screen(&terminal, "middle revision"));
        assert!(!screen(&terminal, "+middle line"));
        view.handle_key(key(KeyCode::Enter));
        draw(&mut terminal, &mut view);
        assert!(screen(&terminal, "+middle line"));
        assert!(!screen(&terminal, "▾ Commit"));
        assert_eq!(view.status_line(80).0, Line::raw("code.rs"));
        view.handle_key(key(KeyCode::Char('-')));

        view.handle_key(key(KeyCode::Char('[')));
        draw(&mut terminal, &mut view);
        assert!(screen(&terminal, "▾ Commit · HEAD~2 ·"));
        assert!(!screen(&terminal, "root revision"));
        assert!(!screen(&terminal, "+// old 3"));
        assert_eq!(view.selected().unwrap().path, PathBuf::from("code.rs"));
        view.handle_key(key(KeyCode::Char('<')));
        assert!(view.status().unwrap().contains("No older commit"));
        view.handle_key(key(KeyCode::Up));
        assert!(matches!(
            view.selected_row(),
            Some(ListRow::Header(Group::Commit))
        ));
        assert!(view.detail.is_none());
        view.handle_key(key(KeyCode::Char('>')));
        assert_eq!(view.commit_depth, 1);
        view.handle_key(key(KeyCode::Char(']')));
        assert_eq!(view.commit_depth, 0);
        assert!(matches!(
            view.selected_row(),
            Some(ListRow::Header(Group::Commit))
        ));
        view.handle_key(key(KeyCode::Char('l')));
        view.handle_key(key(KeyCode::Enter));
        view.handle_key(key(KeyCode::Char(']')));
        let Some(Detail::Patch(diff)) = view.detail.as_ref() else {
            panic!("expected patch")
        };
        assert_eq!(view.scroll.cursor, diff.hunks[1].lines.start);
        assert_eq!(view.commit_depth, 0);
        let (path, location) = view.file_to_open().unwrap();
        assert_eq!(path, file);
        assert_eq!(location.row, Some(32));

        view.handle_key(key(KeyCode::Char('-')));
        view.handle_key(key(KeyCode::Down));
        assert_eq!(view.selected().unwrap().path, PathBuf::from("gone.rs"));
        assert!(view.file_to_open().is_none());
        assert!(
            view.status()
                .unwrap()
                .contains("no longer in the working tree")
        );
    }

    #[test]
    fn aligns_file_stats_to_the_list_edge_and_elides_long_paths_from_the_left() {
        let mut view = GitView::new(&SessionContext::default());
        view.changes = vec![
            Change {
                group: Group::Staged,
                badge: 'M',
                path: "start/very-long-project-directory/src/ui/preview/markdown.rs".into(),
                original: None,
                stats: Stats::Lines {
                    added: 12,
                    removed: 4,
                },
            },
            Change {
                group: Group::Staged,
                badge: 'A',
                path: "assets/logo.png".into(),
                original: None,
                stats: Stats::Binary,
            },
        ];
        view.rebuild_list(None);
        for width in [64, 42] {
            let mut terminal = Terminal::new(TestBackend::new(width, 10)).unwrap();
            terminal
                .draw(|frame| {
                    view.draw(frame, frame.area(), true);
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let right = width;
            let row = |y| {
                (0..right)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            };
            let text = row(1);
            assert!(
                text.contains("M …") && text.contains("/preview/markdown.rs"),
                "{text}"
            );
            assert!(!text.contains("start/"), "{text}");
            assert!(text.ends_with("+12 -4"), "{text}");
            assert_eq!(buffer[(right - 6, 1)].fg, theme::GREEN);
            assert_eq!(buffer[(right - 2, 1)].fg, theme::RED);
            assert_eq!(buffer[(0, 1)].symbol(), "M");
            assert_eq!(buffer[(2, 1)].fg, theme::SELECTED_ROW_TEXT);
            assert_eq!(buffer[(right - 1, 1)].bg, theme::NAVIGATOR_ROW);
            let binary = row(2);
            assert!(
                binary.contains("A assets/logo.png") && binary.ends_with("bin"),
                "{binary}"
            );
        }
    }

    #[test]
    fn list_navigation_keeps_its_selection_and_dims_when_unfocused() {
        let mut view = GitView::new(&SessionContext::default());
        view.changes = (0..10)
            .map(|n| Change {
                group: Group::Staged,
                badge: 'M',
                path: format!("file{n}.txt").into(),
                original: None,
                stats: Stats::Unknown,
            })
            .collect();
        view.rebuild_list(None);
        let mut terminal = Terminal::new(TestBackend::new(50, 6)).unwrap();
        terminal
            .draw(|frame| {
                view.draw(frame, frame.area(), true);
            })
            .unwrap();
        for (ch, expected) in [('d', 4), ('u', 1)] {
            view.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL));
            assert_eq!(view.list.selected(), Some(expected));
        }
        view.handle_key(key(KeyCode::Char('G')));
        assert_eq!(view.list.selected(), Some(10));
        view.handle_key(key(KeyCode::Char('g')));
        assert_eq!(view.list.selected(), Some(10));
        view.handle_key(key(KeyCode::Char('g')));
        assert_eq!(view.list.selected(), Some(0));
        terminal
            .draw(|frame| {
                view.draw(frame, frame.area(), false);
            })
            .unwrap();
        assert_eq!(terminal.backend().buffer()[(49, 0)].bg, theme::ACTIVE_ROW);
        assert!(view.detail.is_none());
    }

    #[test]
    fn collapses_all_sections_and_keeps_counts_visible_in_a_narrow_list() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "-q"]);
        fs::write(root.join("work.rs"), "initial\n").unwrap();
        git(root, &["add", "."]);
        git(
            root,
            &[
                "commit",
                "-qm",
                "a long subject that cannot fit in this narrow list",
            ],
        );
        fs::write(root.join("work.rs"), "committed change\n").unwrap();
        git(root, &["commit", "-qam", "another revision"]);
        fs::write(root.join("work.rs"), "unstaged change\n").unwrap();
        fs::write(root.join("new.rs"), "staged change\n").unwrap();
        git(root, &["add", "new.rs"]);
        fs::write(root.join("free.rs"), "untracked change\n").unwrap();
        let mut view = GitView::new(&SessionContext {
            git_root: Some(root.into()),
            ..SessionContext::default()
        });
        let mut terminal = Terminal::new(TestBackend::new(25, 14)).unwrap();
        for (index, group) in Group::ALL.into_iter().enumerate() {
            if index != 0 {
                view.handle_key(key(KeyCode::Down));
                assert!(
                    matches!(view.selected_row(), Some(ListRow::Header(current)) if current == group)
                );
                view.handle_key(key(KeyCode::Right));
            }
            assert!(view.selected().is_some());
            view.handle_key(key(KeyCode::Char('h')));
            assert!(
                matches!(view.selected_row(), Some(ListRow::Header(current)) if current == group)
            );
            assert!(view.detail.is_none() && view.picture().is_none());
        }
        view.handle_key(key(KeyCode::Char('[')));
        terminal
            .draw(|frame| {
                view.draw(frame, frame.area(), true);
            })
            .unwrap();
        for title in [
            "▸ Staged (1)",
            "▸ Unstaged (1)",
            "▸ Untracked (1)",
            "▸ Commit ·",
        ] {
            assert!(screen(&terminal, title), "{title}");
        }
        let commit_row = (0..14)
            .find(|&y| {
                (0..25)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
                    .contains("▸ Commit")
            })
            .unwrap();
        let rendered: String = (0..25)
            .map(|x| terminal.backend().buffer()[(x, commit_row)].symbol())
            .collect();
        assert!(rendered.contains("▸ Commit · HEAD~1 (1)"), "{rendered}");
        view.mouse(mouse::Action::Click, Position::new(24, commit_row));
        assert!(!view.collapsed.contains(&Group::Commit));
        terminal
            .draw(|frame| {
                view.draw(frame, frame.area(), true);
            })
            .unwrap();
        assert!(screen(&terminal, "▾ Commit · HEAD~1"));
        assert!(matches!(
            view.selected_row(),
            Some(ListRow::Header(Group::Commit))
        ));
        view.handle_key(key(KeyCode::Left));
        view.handle_key(key(KeyCode::Enter));
        assert!(!view.collapsed.contains(&Group::Commit));
        view.handle_key(key(KeyCode::Char('l')));
        assert_eq!(view.selected().unwrap().path, PathBuf::from("work.rs"));
        assert!(view.detail.is_none());
    }

    #[test]
    fn navigates_groups_and_hunks_and_opens_file_at_hunk_line() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let file = root.join("two hunks.rs");
        let original = (1..=40)
            .map(|n| format!("// line {n}\n"))
            .collect::<String>();
        fs::write(&file, &original).unwrap();
        git(root, &["init", "-q"]);
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "initial"]);
        fs::write(
            &file,
            original
                .replace("// line 2\n", "fn first() {}\n")
                .replace("// line 36\n", "fn second() {}\n"),
        )
        .unwrap();
        fs::write(root.join("staged"), "stage\n").unwrap();
        git(root, &["add", "staged"]);
        fs::write(root.join("untracked"), "new\n").unwrap();
        let context = SessionContext {
            git_root: Some(root.into()),
            ..SessionContext::default()
        };
        let mut view = GitView::new(&context);
        let mut terminal = Terminal::new(TestBackend::new(110, 12)).unwrap();
        terminal
            .draw(|frame| {
                view.draw(frame, frame.area(), true);
            })
            .unwrap();
        for text in ["Staged", "Unstaged", "Untracked", "+1 -0", "staged"] {
            assert!(screen(&terminal, text), "{text}");
        }
        view.handle_key(key(KeyCode::Char('j')));
        assert!(matches!(
            view.selected_row(),
            Some(ListRow::Header(Group::Unstaged))
        ));
        assert!(view.detail.is_none());
        view.handle_key(key(KeyCode::Char('j')));
        assert_eq!(view.selected().unwrap().group, Group::Unstaged);
        assert_eq!(view.copy_path(false), Some(PathBuf::from("two hunks.rs")));
        assert_eq!(view.copy_path(true), Some(file.clone()));
        view.handle_key(key(KeyCode::Enter));
        terminal
            .draw(|frame| {
                view.draw(frame, frame.area(), true);
            })
            .unwrap();
        assert!(
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .any(|cell| cell.symbol() == "+" && cell.fg == theme::GREEN)
        );
        assert!(
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .any(|cell| cell.symbol() == "-" && cell.fg == theme::RED)
        );
        assert!(
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .any(|cell| cell.symbol() == "@" && cell.fg == theme::CYAN)
        );
        assert!(screen(&terminal, "2 +fn first() {}"));
        let Detail::Patch(diff) = view.detail.as_ref().unwrap() else {
            panic!("expected patch")
        };
        let first = diff.hunks[0].lines.start;
        let second = diff.hunks[1].lines.start;
        assert!(view.scroll.cursor > first && view.scroll.cursor < second);
        view.handle_key(key(KeyCode::Char(']')));
        assert_eq!(view.scroll.cursor, second);
        view.handle_key(key(KeyCode::Char('[')));
        assert_eq!(view.scroll.cursor, first);
        view.handle_key(key(KeyCode::Char(']')));
        let (path, location) = view.file_to_open().unwrap();
        assert_eq!(path, file);
        assert_eq!(location.row, Some(33));
        assert_eq!(view.copy_path(false), Some(PathBuf::from("two hunks.rs")));
        assert_eq!(view.copy_path(true), Some(file));
        view.handle_key(key(KeyCode::Char('-')));
        assert!(view.detail.is_none());
        view.handle_key(key(KeyCode::Down));
        assert!(matches!(
            view.selected_row(),
            Some(ListRow::Header(Group::Untracked))
        ));
        view.handle_key(key(KeyCode::Right));
        assert_eq!(view.selected().unwrap().group, Group::Untracked);
        fs::write(root.join("untracked"), "new\nsecond\n").unwrap();
        view.refresh(&context);
        assert_eq!(
            view.selected().unwrap().stats,
            Stats::Lines {
                added: 2,
                removed: 0
            }
        );
    }
}
