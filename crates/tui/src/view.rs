use std::{
    collections::HashMap,
    time::{SystemTime, UNIX_EPOCH},
};

use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Margin, Rect},
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, Clear, Paragraph},
};
use rimuru_lens::{ACTIVE_ROW, NAVIGATOR_ROW, SELECTED_ROW_TEXT};
use rimuru_protocol::{Cell, ChildAgent, CursorStyle, Direction, PaneInfo, Status, attr};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::{
    App,
    geometry::{DrawArea, TabGeometry, ToolGeometry},
    input::{BINDINGS, Menu},
    layout::{self, Divider, View},
};

// Herdr TUI's Tokyo Night dark palette.
const INK: Color = Color::Rgb(192, 202, 245);
const MUTED: Color = Color::Rgb(169, 177, 214);
const PANEL: Color = Color::Rgb(26, 27, 38);
pub(crate) const STATUSBAR_BACKGROUND: Color = Color::Rgb(35, 36, 48);
const PREFIX_UNLOCK_ICON: &str = "*";
const ZOOM_INDICATOR: &str = " Z ";
const STATUS_NOTICE_MAX_WIDTH: u16 = 64;
const STATUS_NOTICE_GAP: u16 = 2;
const ARCHIVE_DELETE_LABEL: &str = " d Delete now ";
const SELECTED: Color = Color::Rgb(45, 54, 80);
const SIDEBAR_TITLE: Color = MUTED;
const SIDEBAR_SUBTITLE: Color = Color::Rgb(115, 122, 162);
// Sidebar line from the Tokyo Night reference screenshot, converted to sRGB.
const BORDER: Color = Color::Rgb(83, 92, 126);
const COMMAND_RUNNING: Color = Color::Rgb(115, 122, 145);
const ACCENT: Color = Color::Rgb(122, 162, 247);
pub(crate) const HELP_STYLE: rimuru_lens::help::HelpStyle = rimuru_lens::help::HelpStyle {
    text: INK,
    background: PANEL,
    border: BORDER,
    accent: ACCENT,
};
const SIDEBAR_ROW_HEIGHT: u16 = 2;
const SIDEBAR_HEADER_HEIGHT: u16 = 2;
const BLOCKED: Color = Color::Rgb(224, 175, 104);
const GREEN: Color = Color::Rgb(158, 206, 106);
const ERROR: Color = Color::Rgb(247, 118, 142);
// cli-kit's thinking spinner. See the MIT notice in licenses/cli-kit.txt.
const AGENT_SPINNER: [&str; 8] = ["◌", "○", "◎", "◉", "◉", "◎", "○", "◌"];
pub(crate) const AGENT_SPINNER_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(200);

pub struct Row {
    pub space: String,
    label: String,
    subtitle: String,
    status: Option<Status>,
    icon_color: Color,
    pub rect: Rect,
}

pub struct SwitcherRow {
    pub id: String,
    pub tab: bool,
    pub tab_id: String,
    label: String,
    subtitle: String,
    branch: String,
    status: Option<Status>,
    exited: bool,
}

impl SwitcherRow {
    fn height(&self) -> u16 {
        if self.tab { 2 } else { 1 }
    }
}

pub struct Scene {
    area: Rect,
    pub sidebar: Rect,
    pub docked: bool,
    pub tree: Vec<Row>,
    pub tree_offset: usize,
    pub tree_area: Rect,
    pub tree_height: usize,
    pub switcher_rows: Vec<SwitcherRow>,
    pub switcher_selected: usize,
    pub switcher_offset: usize,
    pub switcher_bar: Rect,
    pub sidebar_open: Rect,
    pub sidebar_close: Rect,
    sidebar_open_label: String,
    pane_label: Option<String>,
    statusbar: Rect,
    status_input: Rect,
    tab_switcher_label: String,
    pub switcher_enabled: bool,
    pub switcher_area: Rect,
    switcher_visible_rows: Vec<(usize, Rect)>,
    child_agent_summary: Option<(Status, String)>,
    child_view_status: Option<&'static str>,
    help_count: usize,
    pub views: Vec<View>,
    pub dividers: Vec<Divider>,
    pub canvas: Rect,
}

impl Scene {
    pub fn area(&self) -> Rect {
        self.area
    }

    pub fn visible_focus(&self, focused: Option<&str>) -> Option<&str> {
        self.views
            .iter()
            .find(|view| Some(view.pane.as_str()) == focused)
            .or_else(|| self.views.first())
            .map(|view| view.pane.as_str())
    }

    pub fn neighbor(&self, focused: Option<&str>, direction: KeyCode) -> Option<&str> {
        let focused = focused?;
        let from = self.views.iter().find(|view| view.pane == focused)?.rect;
        self.views
            .iter()
            .filter_map(|view| {
                let to = view.rect;
                let overlap_x = from.x < to.right() && to.x < from.right();
                let overlap_y = from.y < to.bottom() && to.y < from.bottom();
                let (distance, offset) = match direction {
                    KeyCode::Left if overlap_y => {
                        (from.x.checked_sub(to.right())?, from.y.abs_diff(to.y))
                    }
                    KeyCode::Right if overlap_y => {
                        (to.x.checked_sub(from.right())?, from.y.abs_diff(to.y))
                    }
                    KeyCode::Up if overlap_x => {
                        (from.y.checked_sub(to.bottom())?, from.x.abs_diff(to.x))
                    }
                    KeyCode::Down if overlap_x => {
                        (to.y.checked_sub(from.bottom())?, from.x.abs_diff(to.x))
                    }
                    _ => return None,
                };
                Some(((distance, offset), view.pane.as_str()))
            })
            .min_by_key(|(score, _)| *score)
            .map(|(_, pane)| pane)
    }

    pub fn row_rect(&self, row: &Row) -> Option<Rect> {
        self.visible_tree_rect(row.rect)
    }

    pub fn row_title_rect(&self, row: &Row) -> Option<Rect> {
        self.visible_tree_rect(Rect {
            height: 1,
            ..row.rect
        })
    }

    pub fn has_visible_spinner(&self) -> bool {
        (self
            .switcher_bar
            .x
            .saturating_sub(self.sidebar_open.right())
            > 1
            && self
                .child_agent_summary
                .as_ref()
                .is_some_and(|(status, _)| *status == Status::Working))
            || self.switcher_visible_rows.iter().any(|(index, _)| {
                let row = &self.switcher_rows[*index];
                row.status == Some(Status::Working) && !row.exited
            })
            || self.tree.iter().any(|row| {
                row.status == Some(Status::Working) && self.row_title_rect(row).is_some()
            })
    }

    pub fn switcher_row_at(&self, x: u16, y: u16) -> Option<usize> {
        self.switcher_visible_rows
            .iter()
            .find_map(|(index, rect)| hit(*rect, x, y).then_some(*index))
    }

    fn visible_tree_rect(&self, rect: Rect) -> Option<Rect> {
        let start = usize::from(rect.y).max(self.tree_offset);
        let end =
            usize::from(rect.bottom()).min(self.tree_offset + usize::from(self.tree_area.height));
        (start < end && rect.width > 0).then(|| {
            Rect::new(
                self.tree_area.x + rect.x,
                self.tree_area.y + (start - self.tree_offset) as u16,
                rect.width,
                (end - start) as u16,
            )
        })
    }

    pub fn menu_area(&self, menu: &Menu) -> Rect {
        let width = 18.min(self.area.width);
        let height = (menu.target.labels().len() as u16 + 2).min(self.area.height);
        Rect::new(
            menu.at.0.min(self.area.right() - width),
            menu.at.1.min(self.area.bottom() - height),
            width,
            height,
        )
    }

    pub fn help_area(&self) -> Rect {
        rimuru_lens::help::area(
            self.area,
            (BINDINGS.iter().filter(|binding| binding.visible()).count() + 8) as u16,
        )
    }

    pub fn help_rows(&self) -> usize {
        usize::from(self.help_area().height.saturating_sub(3))
    }

    pub fn archive_area(&self) -> Rect {
        let width = self.area.width.min(76);
        let height = self.area.height.min(18);
        Rect::new(
            self.area.x + (self.area.width - width) / 2,
            self.area.y + (self.area.height - height) / 2,
            width,
            height,
        )
    }

    pub fn archive_list(&self) -> Rect {
        let inner = self.archive_area().inner(Margin::new(1, 1));
        Rect {
            height: inner.height.saturating_sub(3).max(inner.height.min(1)),
            ..inner
        }
    }

    pub fn archive_delete_button(&self) -> Rect {
        let inner = self.archive_area().inner(Margin::new(1, 1));
        if inner.height < 2 {
            return Rect::default();
        }
        Rect::new(
            inner.x,
            inner.bottom() - 1,
            inner.width.min(ARCHIVE_DELETE_LABEL.width() as u16),
            1,
        )
    }

    fn visible_tools<'a>(&'a self, app: &App) -> impl Iterator<Item = &'a View> {
        self.views
            .iter()
            .filter(|view| app.builtin(&view.pane).is_some())
    }

    pub fn tool_at(&self, app: &App, x: u16, y: u16) -> Option<&str> {
        self.pane_at(x, y)
            .filter(|view| app.builtin(&view.pane).is_some())
            .map(|view| view.pane.as_str())
    }

    pub fn pane_at(&self, x: u16, y: u16) -> Option<&View> {
        self.views
            .iter()
            .rev()
            .find(|view| !view.mouse_passthrough && hit(view.rect, x, y))
    }

    pub fn measure<'a>(&'a self, app: &'a App) -> Option<TabGeometry<'a>> {
        let tab = app.current_tab()?;
        let measure = |rect| DrawArea::measure(rect, app.metrics);
        let tool_panes = self
            .visible_tools(app)
            .filter_map(|view| {
                Some(ToolGeometry {
                    pane: &view.pane,
                    source: app.pane_info(&view.pane)?.referrer_pane.as_deref()?,
                    area: measure(view.rect),
                })
            })
            .collect();
        Some(TabGeometry {
            tab,
            area: measure(self.canvas),
            panes: self
                .views
                .iter()
                .map(|view| (view.pane.as_str(), measure(view.rect)))
                .collect(),
            tool_panes,
        })
    }

    pub fn overlays(&self, app: &App) -> Vec<Rect> {
        vec![
            self.sidebar,
            self.status_input,
            self.switcher_bar,
            self.switcher_area,
            app.focus
                .as_deref()
                .and_then(|pane| app.tool_panes.get(pane))
                .and_then(|lens| lens.help_area(self.area))
                .unwrap_or_default(),
            self.copy_reference_popup(app)
                .map_or_else(Rect::default, |popup| popup.area),
            app.help.map_or_else(Rect::default, |_| self.help_area()),
            app.archives
                .as_ref()
                .map_or_else(Rect::default, |_| self.archive_area()),
            app.menu
                .as_ref()
                .map_or_else(Rect::default, |menu| self.menu_area(menu)),
        ]
    }

    fn copy_reference_popup(&self, app: &App) -> Option<CopyReferencePopup> {
        let mode = app.active_copy_mode()?;
        if mode.mouse_drag {
            return None;
        }
        let reference = mode.current_reference()?;
        let view = self.views.iter().find(|view| view.pane == mode.pane)?;
        CopyReferencePopup::new(
            view.rect,
            mode.cursor,
            &mode.reference_label(&reference.target),
            mode.notice.as_deref(),
        )
    }

    pub fn help_max_offset(&self) -> usize {
        self.help_count.saturating_sub(self.help_rows())
    }

    pub fn new(app: &App, area: Rect) -> Self {
        let entering_input = app.prompt.is_some();
        let header = u16::from(area.height > 1 && area.width > 0);
        let help_count = if app.help.is_some() {
            help_entries(app).count()
        } else {
            0
        };
        let docked = app.sidebar_docked && area.width > 64;
        let visible = app.sidebar || (docked && !app.sidebar_hidden);
        let max_width = if docked {
            area.width.saturating_sub(8)
        } else {
            area.width
        };
        let sidebar_width = if visible {
            app.sidebar_width.min(max_width)
        } else {
            0
        };
        let sidebar = Rect::new(area.x, area.y, sidebar_width, area.height);
        let statusbar = Rect::new(sidebar.right(), area.y, area.width - sidebar_width, header);
        let status_input = if !entering_input || area.is_empty() {
            Rect::default()
        } else if statusbar.is_empty() {
            Rect::new(area.x, area.y, area.width.div_ceil(2), 1)
        } else {
            Rect::new(statusbar.x, statusbar.y, statusbar.width.div_ceil(2), 1)
        };
        let sidebar_header = sidebar.height.min(SIDEBAR_HEADER_HEIGHT);
        let sidebar_close = if sidebar.width > 1 && sidebar.height > sidebar_header {
            Rect::new(sidebar.right() - 2, sidebar.bottom() - 1, 1, 1)
        } else {
            Rect::default()
        };
        let tree_area = Rect::new(
            sidebar.x,
            sidebar.y + sidebar_header,
            sidebar.width.saturating_sub(1),
            sidebar.height - sidebar_header - sidebar_close.height,
        );
        let tree = if tree_area.is_empty() {
            Vec::new()
        } else {
            tree_rows(app, tree_area.width)
        };
        let tree_height = tree.len() * usize::from(SIDEBAR_ROW_HEIGHT);
        let tree_offset = app
            .sidebar_offset
            .min(tree_height.saturating_sub(usize::from(tree_area.height)));
        let dock_width = if docked { sidebar_width } else { 0 };
        let width = area.width - dock_width;
        let canvas = Rect::new(
            area.x + dock_width,
            statusbar.bottom(),
            width,
            area.height.saturating_sub(header),
        );
        let mut switcher_rows = Vec::new();
        let mut child_summary = None;
        let mut child_view_status = None;
        let mut tab_switcher_label = String::new();
        let mut views = Vec::new();
        let mut dividers = Vec::new();
        if let Some(doc) = app.layout_doc() {
            let roots = layout::tab_roots(doc);
            let active = roots
                .iter()
                .position(|(id, _, _)| Some(*id) == app.current_tab())
                .unwrap_or(0);
            if let Some((_, _, node)) = roots.get(active) {
                let panes = app.space().map_or(&[][..], |space| space.panes.as_slice());
                (views, dividers) = layout::views(node, canvas, panes);
                if let Some(pane) = &app.zoom
                    && views.iter().any(|view| &view.pane == pane)
                {
                    views = vec![View {
                        pane: pane.clone(),
                        rect: canvas,
                        mouse_passthrough: app
                            .pane_info(pane)
                            .is_some_and(|info| info.presentation.mouse_passthrough),
                    }];
                    dividers.clear();
                }
            }

            if let Some(space) = app.space() {
                let mut children = HashMap::<&str, Vec<&ChildAgent>>::new();
                for agent in &space.agents {
                    children.entry(&agent.parent).or_default().push(agent);
                }
                for (index, (id, title, root)) in roots.iter().enumerate() {
                    if app.tab_switcher.is_some() || index == active {
                        let mut panes = Vec::new();
                        root.pane_ids(&mut panes);
                        let first_child = switcher_rows.len() + 1;
                        let label =
                            title.map_or_else(|| format!("Tab {}", index + 1), str::to_owned);
                        let pane = representative_pane(
                            &space.panes,
                            &panes,
                            app.tab_history
                                .get(&space.id)
                                .and_then(|history| history.focused_panes.get(&history.active)),
                        );
                        switcher_rows.push(SwitcherRow {
                            id: (*id).to_owned(),
                            tab: true,
                            tab_id: (*id).to_owned(),
                            label,
                            subtitle: pane_display_name(app, pane).to_owned(),
                            branch: String::new(),
                            status: None,
                            exited: false,
                        });
                        let agents = panes
                            .iter()
                            .flat_map(|pane| children.get(pane).into_iter().flatten().copied());
                        append_agents(&mut switcher_rows, &children, agents.collect(), "", id);
                        if index == active {
                            let name = &switcher_rows[first_child - 1].label;
                            if let Some((child, unlocked)) = &app.child_view {
                                let path = child_agent_path(&space.agents, child);
                                tab_switcher_label = format!("{name} / {} ▾", path.join(" / "));
                                child_view_status = Some(
                                    if space
                                        .agents
                                        .iter()
                                        .any(|agent| agent.id == *child && agent.exited)
                                    {
                                        "Exited"
                                    } else if *unlocked {
                                        "Input unlocked"
                                    } else {
                                        "Read-only"
                                    },
                                );
                            } else {
                                tab_switcher_label = format!("{name} ▾");
                                child_summary = child_agent_summary(&switcher_rows[first_child..]);
                            }
                        }
                    }
                }
            }
        }
        if let Some((id, _)) = &app.child_view {
            views = vec![View {
                pane: id.clone(),
                rect: canvas,
                mouse_passthrough: false,
            }];
            dividers.clear();
        }
        let switcher_enabled = !switcher_rows.is_empty()
            && !app.sidebar
            && app.archives.is_none()
            && app.help.is_none()
            && app.prompt.is_none()
            && !app.resize_mode
            && header > 0;
        let pane_label = focused_pane_name(app).map(|name| clip_text(name, usize::MAX));
        let mut sidebar_open_label = String::new();
        if sidebar.is_empty() && header > 0 && !entering_input {
            let name = app.space().map_or("spaces", |space| space.name.as_str());
            let width = usize::from(statusbar.width);
            let tab_width = tab_switcher_label.width();
            let activity =
                child_view_status.map_or(tab_width.div_ceil(2).max(1), |status| status.width() + 2);
            let budget = width
                .saturating_sub(tab_width + activity)
                .max(width / 2)
                .max(1);
            sidebar_open_label = if let Some(program) = pane_label.as_deref()
                && budget >= 7
            {
                let text_width = budget - " ·  ▸".width();
                let name_width = name
                    .width()
                    .min(text_width - program.width().min(text_width / 2));
                let name = clip_text(name, name_width);
                let program = clip_text(program, text_width - name.width());
                format!("{name} · {program} ▸")
            } else if budget > 2 {
                format!("{} ▸", clip_text(name, budget - 2))
            } else {
                "▸".into()
            };
        }
        let sidebar_open_width = sidebar_open_label.width() as u16;
        let sidebar_open = if app.notice.is_some() {
            Rect::default()
        } else {
            Rect::new(statusbar.x, statusbar.y, sidebar_open_width, header)
        };
        let status_width = usize::from(statusbar.width - sidebar_open_width);
        let activity_width = child_view_status.map_or(status_width / 3, |status| {
            (status.width() + 2).min(status_width / 2)
        });
        let available = if entering_input {
            statusbar
                .right()
                .saturating_sub(status_input.right())
                .min(statusbar.width)
        } else {
            (status_width - activity_width) as u16
        };
        let bar_width = tab_switcher_label.width().min(usize::from(available)) as u16;
        let switcher_enabled = switcher_enabled && bar_width > 0;
        let switcher_bar = Rect::new(
            statusbar.right() - bar_width,
            statusbar.y,
            bar_width,
            header,
        );
        let open = switcher_enabled && app.tab_switcher.is_some();
        let popup_width = switcher_rows
            .iter()
            .map(|row| {
                (row.branch.width() + row.label.width() + if row.exited { 16 } else { 7 })
                    .max(row.subtitle.width() + 6)
            })
            .max()
            .unwrap_or(0)
            .max(32)
            .min(usize::from(statusbar.width)) as u16;
        let available_height = area.height.saturating_sub(1);
        let border_height = if popup_width >= 3 && available_height >= 3 {
            2
        } else {
            0
        };
        let popup_height = (switcher_rows
            .iter()
            .map(|row| usize::from(row.height()))
            .sum::<usize>()
            + border_height)
            .min(usize::from(available_height));
        let switcher_area = if open {
            Rect::new(
                switcher_bar.right() - popup_width,
                switcher_bar.bottom(),
                popup_width,
                popup_height as u16,
            )
        } else {
            Rect::default()
        };
        let switcher_selected = app
            .tab_switcher
            .as_ref()
            .and_then(|selected| switcher_rows.iter().position(|row| &row.id == selected))
            .or_else(|| {
                switcher_rows
                    .iter()
                    .position(|row| Some(row.id.as_str()) == app.current_tab())
            })
            .unwrap_or(0);
        let inner = switcher_block(switcher_area).inner(switcher_area);
        let (switcher_offset, switcher_visible_rows) = switcher_viewport(
            &switcher_rows,
            switcher_selected,
            app.tab_switcher_offset,
            inner,
        );
        Self {
            area,
            sidebar,
            docked,
            tree,
            tree_offset,
            tree_area,
            tree_height,
            switcher_rows,
            switcher_selected,
            switcher_offset,
            switcher_bar,
            sidebar_open,
            sidebar_close,
            sidebar_open_label,
            pane_label,
            statusbar,
            status_input,
            tab_switcher_label,
            switcher_enabled,
            switcher_area,
            switcher_visible_rows,
            child_agent_summary: child_summary,
            child_view_status,
            help_count,
            views,
            dividers,
            canvas,
        }
    }
}

pub fn hit(rect: Rect, x: u16, y: u16) -> bool {
    x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom()
}

fn switcher_block(area: Rect) -> Block<'static> {
    let borders = if area.width >= 3 && area.height >= 3 {
        Borders::ALL
    } else {
        Borders::NONE
    };
    Block::default()
        .borders(borders)
        .style(Style::new().fg(INK))
        .border_style(Style::new().fg(BORDER))
}

fn switcher_viewport(
    rows: &[SwitcherRow],
    selected: usize,
    offset: usize,
    area: Rect,
) -> (usize, Vec<(usize, Rect)>) {
    if area.is_empty() || rows.is_empty() {
        return (0, Vec::new());
    }
    let height = usize::from(area.height);
    let mut selected_height = usize::from(rows[selected].height()).min(height);
    let mut latest_visible_start = selected;
    for row in rows[..selected].iter().rev() {
        selected_height += usize::from(row.height());
        if selected_height > height {
            break;
        }
        latest_visible_start -= 1;
    }

    let mut end_height = 0;
    let mut max_offset = rows.len();
    for row in rows.iter().rev() {
        end_height += usize::from(row.height());
        if end_height > height && max_offset < rows.len() {
            break;
        }
        max_offset -= 1;
    }

    let start = offset
        .min(selected)
        .max(latest_visible_start)
        .min(max_offset);
    let mut y = area.y;
    let visible = rows
        .iter()
        .enumerate()
        .skip(start)
        .map_while(|(index, row)| {
            let height = row.height().min(area.bottom() - y);
            if height == 0 || (height < row.height() && index != selected) {
                return None;
            }
            let rect = Rect::new(area.x, y, area.width, height);
            y += height;
            Some((index, rect))
        })
        .collect();
    (start, visible)
}

fn append_agents(
    rows: &mut Vec<SwitcherRow>,
    children: &HashMap<&str, Vec<&ChildAgent>>,
    agents: Vec<&ChildAgent>,
    prefix: &str,
    tab_id: &str,
) {
    let count = agents.len();
    for (index, agent) in agents.into_iter().enumerate() {
        let last = index + 1 == count;
        rows.push(SwitcherRow {
            id: agent.id.clone(),
            tab: false,
            tab_id: tab_id.into(),
            label: agent.name.clone(),
            subtitle: String::new(),
            branch: format!("{prefix}{}", if last { "└─ " } else { "├─ " }),
            status: agent.status,
            exited: agent.exited,
        });
        if let Some(descendants) = children.get(agent.id.as_str()) {
            let prefix = format!("{prefix}{}", if last { "   " } else { "│  " });
            append_agents(rows, children, descendants.clone(), &prefix, tab_id);
        }
    }
}

fn child_agent_path<'a>(agents: &'a [ChildAgent], mut pane: &'a str) -> Vec<&'a str> {
    let mut path = Vec::new();
    for _ in agents {
        let Some(agent) = agents.iter().find(|agent| agent.id == pane) else {
            break;
        };
        path.push(agent.name.as_str());
        pane = &agent.parent;
    }
    path.reverse();
    path
}

fn child_agent_summary(rows: &[SwitcherRow]) -> Option<(Status, String)> {
    let live = rows.iter().filter(|row| !row.exited);
    let status = live
        .clone()
        .filter_map(|row| row.status)
        .filter(|status| matches!(status, Status::Working | Status::Blocked | Status::Error))
        .max_by_key(|status| status.priority())
        .or_else(|| (!rows.is_empty()).then_some(Status::Idle))?;
    let label = if status == Status::Idle {
        agent_count(rows.len())
    } else {
        let mut active = live.filter(|row| row.status == Some(status));
        let first = active.next().expect("summary status comes from an agent");
        let count = 1 + active.count();
        if count == 1 {
            first.label.clone()
        } else {
            agent_count(count)
        }
    };
    Some((status, label))
}

fn agent_count(count: usize) -> String {
    format!("{count} child agent{}", if count == 1 { "" } else { "s" })
}

fn clip_text(text: &str, columns: usize) -> String {
    let mut width = 0;
    text.chars()
        .filter(|c| !c.is_control())
        .take_while(|c| {
            width += c.width().unwrap_or(0);
            width <= columns
        })
        .collect()
}

fn representative_pane<'a>(
    panes: &'a [PaneInfo],
    tab_panes: &[&str],
    focus: Option<&String>,
) -> Option<&'a PaneInfo> {
    let id = focus
        .map(String::as_str)
        .filter(|id| tab_panes.contains(id))
        .or_else(|| tab_panes.first().copied())?;
    panes.iter().find(|pane| pane.id == id)
}

fn pane_display_name<'a>(app: &App, pane: Option<&'a PaneInfo>) -> &'a str {
    pane.and_then(|pane| {
        if app.copy_modes.contains_key(&pane.id) {
            return Some("Copy");
        }
        pane.builtin
            .as_ref()
            .map(|tool| tool.view)
            .or(pane.presentation.tool)
            .map(|tool| tool.title())
            .or(pane.presentation.status_title.as_deref())
            .or_else(|| pane.agent_app.as_deref().map(harness_name))
            .or(pane.foreground_program.as_deref())
    })
    .unwrap_or("Terminal")
}

fn focused_pane_name(app: &App) -> Option<&str> {
    let id = app.viewed_pane()?;
    if app.child_view.is_some() {
        if app.copy_modes.contains_key(id) {
            return Some("Copy");
        }
        return Some(
            app.space()?
                .agents
                .iter()
                .find(|agent| agent.id == id)
                .and_then(|agent| agent.agent_app.as_deref())
                .map_or("Agent", harness_name),
        );
    }
    Some(pane_display_name(app, app.pane_info(id)))
}

fn tree_rows(app: &App, width: u16) -> Vec<Row> {
    let mut rows = Vec::new();
    for space in &app.spaces {
        let tabs = layout::tab_roots(&space.layout);
        let active = app
            .tab_history
            .get(&space.id)
            .map(|history| &history.active);
        let tab = tabs
            .iter()
            .find(|(id, _, _)| active.is_some_and(|active| active == id))
            .or_else(|| tabs.first());
        let mut panes = Vec::new();
        if let Some((_, _, node)) = tab {
            node.pane_ids(&mut panes);
        }
        let tab_panes = space
            .panes
            .iter()
            .filter(|pane| panes.contains(&pane.id.as_str()));
        let pane = representative_pane(
            &space.panes,
            &panes,
            app.tab_history
                .get(&space.id)
                .and_then(|history| history.focused_panes.get(&history.active)),
        );
        let program = pane_display_name(app, pane);
        let status = tab_panes
            .clone()
            .filter_map(|pane| match pane.agent_status {
                Some(Status::Idle | Status::Done) => {
                    let seen = app
                        .seen_agent_completions
                        .get(&pane.id)
                        .copied()
                        .unwrap_or(0);
                    Some(if pane.agent_completion > seen {
                        Status::Done
                    } else {
                        Status::Idle
                    })
                }
                other => other,
            })
            .max_by_key(|status| status.priority());
        let (symbol, color) = if let Some(status) = status {
            (badge(status), status_color(status))
        } else if tab_panes.clone().any(|pane| pane.foreground_running) {
            ('●', COMMAND_RUNNING)
        } else if tab_panes.clone().any(|pane| pane.foreground_failed) {
            ('●', ERROR)
        } else {
            ('○', GREEN)
        };
        let reference = if space.worktree.is_some() {
            space.git_ref.as_deref()
        } else {
            pane.and_then(|pane| pane.git_ref.as_deref())
                .filter(|name| !name.starts_with("HEAD "))
        };
        let subtitle = if space.creating_worktree {
            "Creating worktree…".into()
        } else {
            match reference {
                Some(reference) => match reference.strip_prefix("HEAD ") {
                    Some(hash) => format!("{program} · ({hash})"),
                    None => format!("{program} · {reference}"),
                },
                None => program.to_owned(),
            }
        };
        let index = rows.len().saturating_mul(usize::from(SIDEBAR_ROW_HEIGHT));
        rows.push(Row {
            space: space.id.clone(),
            label: format!("{symbol} {}", space.name)
                .chars()
                .filter(|ch| !ch.is_control())
                .collect(),
            subtitle: subtitle.chars().filter(|ch| !ch.is_control()).collect(),
            status,
            icon_color: color,
            rect: Rect::new(
                0,
                u16::try_from(index).unwrap_or(u16::MAX),
                width,
                SIDEBAR_ROW_HEIGHT,
            ),
        });
    }
    rows
}

pub(crate) fn harness_name(app: &str) -> &str {
    match app {
        "opencode" => "OpenCode",
        "codex" => "Codex",
        "agy" | "antigravity" | "antigravity-cli" => "Antigravity",
        _ => app,
    }
}

fn badge(status: Status) -> char {
    match status {
        Status::Blocked | Status::Error => '!',
        Status::Working => '●',
        Status::Idle => '○',
        Status::Done => '✓',
    }
}

fn status_color(status: Status) -> Color {
    match status {
        Status::Working => ACCENT,
        Status::Blocked => BLOCKED,
        Status::Error => ERROR,
        Status::Idle => GREEN,
        Status::Done => GREEN,
    }
}

pub fn draw(
    app: &mut App,
    scene: &Scene,
    frame: &mut Frame<'_>,
    image_cells: bool,
) -> (bool, Vec<(String, Rect)>, Option<CursorStyle>) {
    // Ratatui can resize its buffer after the event loop measured the terminal.
    let resized = (frame.area() != scene.area()).then(|| Scene::new(app, frame.area()));
    let scene = resized.as_ref().unwrap_or(scene);
    let bar_style = Style::new().fg(MUTED).bg(PANEL);
    let focused = scene
        .views
        .iter()
        .find(|view| Some(&view.pane) == app.focus.as_ref());
    for item in &scene.dividers {
        divider(
            frame,
            item.rect,
            item.direction,
            focused.map(|pane| pane.rect),
        );
    }
    join_dividers(frame, scene);
    if scene.views.is_empty() {
        let hint = if app.space_id.is_some() {
            "Ctrl+B c  New tab"
        } else {
            "Ctrl+B Ctrl+C  New Space"
        };
        line(
            frame,
            Rect::new(
                scene.canvas.x,
                scene.canvas.y,
                scene.canvas.width,
                scene.canvas.height.min(1),
            ),
            hint,
            Style::new().fg(MUTED),
        );
    }
    let overlays = scene.overlays(app);
    let mut tool_images = Vec::new();
    let mut cursor_style = None;
    for view in &scene.views {
        if app.builtin(&view.pane).is_some() {
            if let Some(image) = draw_tool_pane(app, frame, view, image_cells) {
                tool_images.push((view.pane.clone(), image));
            }
            continue;
        }
        let focused = Some(view.pane.as_str()) == app.input_pane();
        let body = view.rect;
        if let Some((snapshot, frozen)) = app.display_frame(&view.pane) {
            let copy = app.copy_modes.get(&view.pane);
            paint_terminal(frame, body, snapshot, copy, overlays.iter().copied());
            let cursor = if frozen {
                copy.filter(|_| Some(view.pane.as_str()) == app.viewed_pane())
                    .map(|copy| copy.cursor)
            } else {
                snapshot.cursor.filter(|_| focused)
            };
            if app.host_focused
                && app.prompt.is_none()
                && app.help.is_none()
                && app.archives.is_none()
                && !app.sidebar
                && !app.resize_mode
                && app.menu.is_none()
                && app.tab_switcher.is_none()
                && let Some((x, y)) = cursor.filter(|(x, y)| {
                    *x < body.width
                        && *y < body.height
                        && !overlays
                            .iter()
                            .any(|&area| hit(area, body.x + *x, body.y + *y))
                })
            {
                frame.set_cursor_position((body.x + x, body.y + y));
                if !frozen {
                    cursor_style = snapshot.cursor_style;
                }
            }
        }
    }
    if let Some(popup) = scene.copy_reference_popup(app) {
        popup.draw(frame);
    }
    draw_sidebar(app, scene, frame);
    if scene.docked && !scene.sidebar.is_empty() {
        for item in &scene.dividers {
            if item.direction == Direction::Vertical
                && item.rect.x == scene.canvas.x
                && let Some(cell) = frame
                    .buffer_mut()
                    .cell_mut((scene.sidebar.right() - 1, item.rect.y))
            {
                cell.set_symbol("├");
            }
        }
    }
    draw_statusbar(app, scene, frame);
    if let Some(lens) = app
        .focus
        .as_deref()
        .and_then(|pane| app.tool_panes.get_mut(pane))
    {
        lens.draw_help(frame, HELP_STYLE);
    }
    if let Some(offset) = app.help {
        draw_help(app, scene, frame, offset);
    }
    if app.archives.is_some() {
        draw_archives(app, scene, frame);
    }
    if let Some(menu) = &app.menu {
        let rect = scene.menu_area(menu);
        let block = Block::default()
            .borders(Borders::ALL)
            .style(bar_style)
            .border_style(Style::new().fg(BORDER));
        let content = block.inner(rect);
        frame.render_widget(Clear, rect);
        frame.render_widget(block, rect);
        for (index, label) in menu
            .target
            .labels()
            .iter()
            .take(content.height as usize)
            .enumerate()
        {
            let style = if index == menu.selected {
                bar_style.fg(INK).bg(SELECTED)
            } else {
                bar_style
            };
            line(
                frame,
                Rect::new(content.x, content.y + index as u16, content.width, 1),
                label,
                style,
            );
        }
    }
    draw_switcher_popup(app, scene, frame);
    draw_status_input(app, scene.status_input, frame);
    tool_images.retain(|(_, area)| {
        !image_cells
            && resized.is_none()
            && !(app.help.is_some() && area.intersects(scene.help_area()))
            && !(app.archives.is_some() && area.intersects(scene.archive_area()))
            && !app
                .menu
                .as_ref()
                .is_some_and(|menu| area.intersects(scene.menu_area(menu)))
            && !area.intersects(scene.sidebar)
            && !area.intersects(scene.status_input)
            && !area.intersects(scene.switcher_area)
    });
    (resized.is_some(), tool_images, cursor_style)
}

fn paint_terminal(
    frame: &mut Frame<'_>,
    body: Rect,
    snapshot: &rimuru_protocol::PaneFrame,
    copy: Option<&crate::input::CopyMode>,
    overlays: impl Iterator<Item = Rect> + Clone,
) {
    let mut references = copy
        .into_iter()
        .flat_map(|copy| copy.highlighted_reference_spans())
        .peekable();
    for (y, row) in snapshot.rows.iter().take(body.height as usize).enumerate() {
        let reference = references.next_if(|span| usize::from(span.row) == y);
        for (x, cell) in row.iter().take(body.width as usize).enumerate() {
            if cell.attrs & attr::WIDE_TAIL != 0 {
                continue;
            }
            let width = cell.text.width();
            let (col, row) = (body.x + x as u16, body.y + y as u16);
            // Ratatui skips the trailing display cells of wide glyphs.
            // Blank a clipped glyph so those cells can draw an overlay border.
            let text = if cell.text.is_empty()
                || x + width > usize::from(body.width)
                || cell.text.starts_with('\u{10eeee}')
                || (width > 1 && crosses_overlay(col, row, width as u16, overlays.clone()))
            {
                " "
            } else {
                &cell.text
            };
            if let Some(dest) = frame.buffer_mut().cell_mut((col, row)) {
                let mut style = cell_style(cell);
                if reference.is_some_and(|span| span.columns.contains(&(x as u16))) {
                    style = style.fg(ACCENT).add_modifier(Modifier::UNDERLINED);
                }
                if copy.is_some_and(|copy| {
                    (x..(x + width.max(1)).min(usize::from(body.width)))
                        .any(|column| copy.contains(snapshot, column as u16, y as u16))
                }) {
                    style = style.patch(rimuru_lens::TEXT_SELECTION);
                }
                dest.set_symbol(text).set_style(style);
            }
        }
    }
}

fn draw_tool_pane(
    app: &mut App,
    frame: &mut Frame<'_>,
    view: &View,
    image_cells: bool,
) -> Option<Rect> {
    let area = view.rect;
    if area.is_empty() {
        return None;
    }
    let info = app.pane_info(&view.pane)?;
    let review_enabled = info
        .referrer_pane
        .as_deref()
        .is_some_and(|source| app.pane_info(source).is_some() && app.is_agent_pane(source));
    let focused = app.focus.as_ref() == Some(&view.pane)
        && app.host_focused
        && app.help.is_none()
        && app.prompt.is_none()
        && app.archives.is_none()
        && app.tab_switcher.is_none()
        && app.menu.is_none()
        && !app.sidebar
        && !app.resize_mode;
    let lens = app.tool_content(&view.pane)?;
    lens.set_review_enabled(review_enabled);
    frame.render_widget(Clear, area);
    let image = lens
        .draw(frame, area, STATUSBAR_BACKGROUND, focused)
        .filter(|area| {
            !focused
                || lens
                    .help_area(frame.area())
                    .is_none_or(|help| !area.intersects(help))
        });
    if image_cells && let Some(area) = image {
        lens.draw_image_cells(frame, area);
    }
    image
}

fn crosses_overlay(x: u16, y: u16, width: u16, mut overlays: impl Iterator<Item = Rect>) -> bool {
    let end = x + width;
    overlays.any(|area| {
        !area.is_empty()
            && y >= area.y
            && y < area.bottom()
            && ((x < area.x && end > area.x) || (x < area.right() && end > area.right()))
    })
}

fn draw_archives(app: &App, scene: &Scene, frame: &mut Frame<'_>) {
    let Some(browser) = &app.archives else {
        return;
    };
    let area = scene.archive_area();
    if area.is_empty() {
        return;
    }
    let style = Style::new().fg(INK).bg(PANEL);
    let block = Block::default()
        .title(" Archived Spaces ")
        .borders(Borders::ALL)
        .style(style)
        .border_style(Style::new().fg(BORDER));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    let list = scene.archive_list();
    if list.is_empty() {
        return;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let offset = browser.offset(list.height);
    for (row, entry) in browser
        .spaces
        .iter()
        .skip(offset)
        .take(list.height.into())
        .enumerate()
    {
        let selected = offset + row == browser.selected;
        let color = if selected {
            style.bg(NAVIGATOR_ROW)
        } else {
            style
        };
        line(
            frame,
            Rect::new(list.x, list.y + row as u16, list.width, 1),
            &format!(" {:<6} {}", entry.id, entry.name),
            color,
        );
    }
    if browser.spaces.is_empty() {
        line(
            frame,
            Rect { height: 1, ..list },
            " No archived Spaces",
            style.fg(MUTED),
        );
    }

    let selected = browser.spaces.get(browser.selected);
    let restorable = selected.is_some_and(|entry| !entry.purging && entry.expires_at > now);
    let footer = |row| Rect::new(inner.x, inner.bottom() - row, inner.width, 1);
    if let Some(entry) = selected {
        if inner.height >= 4 {
            line(
                frame,
                footer(3),
                &format!(" {}", entry.cwd),
                style.fg(MUTED),
            );
        }
        if inner.height >= 3 {
            let (status, color) = if let Some(error) = entry.cleanup_error.as_deref() {
                (error.to_owned(), ERROR)
            } else if entry.purging {
                ("Deleting archive…".into(), BLOCKED)
            } else if restorable {
                let remaining = entry.expires_at.saturating_sub(now);
                let duration = if remaining >= 86_400 {
                    format!("{}d {}h", remaining / 86_400, remaining / 3_600 % 24)
                } else if remaining >= 3_600 {
                    format!("{}h {}m", remaining / 3_600, remaining / 60 % 60)
                } else {
                    format!("{}m", remaining.div_ceil(60))
                };
                (format!("Expires in {duration}"), MUTED)
            } else {
                ("Expired · awaiting cleanup".into(), BLOCKED)
            };
            line(frame, footer(2), &format!(" {status}"), style.fg(color));
        }
    }
    if inner.height >= 2 {
        if let Some((_, name)) = &browser.confirm_delete {
            let choices = " [y/N]";
            let area = footer(1);
            let label = clip_text(
                &format!(" Permanently delete {name}?"),
                usize::from(area.width).saturating_sub(choices.width()),
            );
            line(frame, area, &format!("{label}{choices}"), style.fg(ERROR));
            if inner.height >= 3 {
                line(
                    frame,
                    footer(2),
                    " Deletes the archive and its bound agent sessions",
                    style.fg(MUTED),
                );
            }
            return;
        }
        let mut hints = footer(1);
        if selected.is_some_and(|entry| !entry.purging) {
            let button = scene.archive_delete_button();
            line(frame, button, ARCHIVE_DELETE_LABEL, style.fg(ACCENT));
            hints.x = button.right();
            hints.width -= button.width;
        }
        let hint = if restorable {
            " ↑↓ Select   Enter Restore   Esc Close"
        } else if selected.is_some() {
            " ↑↓ Select   Esc Close"
        } else {
            " Esc Close"
        };
        line(frame, hints, hint, style.fg(ACCENT));
    }
}

struct CopyReferencePopup {
    area: Rect,
    lines: Vec<String>,
}

impl CopyReferencePopup {
    fn new(pane: Rect, cursor: (u16, u16), target: &str, notice: Option<&str>) -> Option<Self> {
        if cursor.0 >= pane.width || cursor.1 >= pane.height || pane.width < 4 {
            return None;
        }
        let capacity = usize::from(pane.width.saturating_sub(2).min(96));
        let above = cursor.1;
        let below = pane.height - cursor.1 - 1;
        let available = usize::from(above.max(below));
        if available == 0 {
            return None;
        }

        let mut lines = vec![String::new()];
        for text in [Some(target), notice].into_iter().flatten() {
            if !lines.last().unwrap().is_empty() {
                lines.push(String::new());
            }
            let text: String = text.chars().filter(|c| !c.is_control()).collect();
            let mut width = 0;
            for grapheme in text.graphemes(true) {
                let grapheme = if grapheme.width() <= capacity {
                    grapheme
                } else {
                    "…"
                };
                let size = grapheme.width();
                if width + size > capacity {
                    lines.push(String::new());
                    width = 0;
                }
                if lines.len() > available {
                    break;
                }
                lines.last_mut().unwrap().push_str(grapheme);
                width += size;
            }
            if lines.len() > available {
                lines.truncate(available);
                let line = lines.last_mut().unwrap();
                *line = format!("{}…", clip_text(line, capacity - 1));
                break;
            }
        }
        let width = lines.iter().map(|line| line.width()).max()? as u16 + 2;
        let height = lines.len() as u16;
        let cursor_y = pane.y + cursor.1;
        let y = if height <= below {
            cursor_y + 1
        } else {
            cursor_y - height
        };
        let x = (pane.x + cursor.0).min(pane.right() - width);
        Some(Self {
            area: Rect::new(x, y, width, height),
            lines,
        })
    }

    fn draw(self, frame: &mut Frame<'_>) {
        frame.render_widget(Clear, self.area);
        let style = Style::new().fg(INK).bg(SELECTED);
        for (row, text) in self.lines.iter().enumerate() {
            let area = Rect::new(self.area.x, self.area.y + row as u16, self.area.width, 1);
            line(frame, area, &format!(" {text} "), style);
        }
    }
}

fn draw_statusbar(app: &App, scene: &Scene, frame: &mut Frame<'_>) {
    let style = Style::new().fg(INK).bg(STATUSBAR_BACKGROUND);
    let name_style = style.add_modifier(Modifier::BOLD);
    let bar = scene.switcher_bar;
    if !scene.status_input.is_empty() {
        frame.buffer_mut().set_style(scene.statusbar, style);
        line(frame, bar, &scene.tab_switcher_label, name_style);
        return;
    }
    line(frame, bar, &scene.tab_switcher_label, name_style);
    let left = scene.sidebar_open.right().max(scene.statusbar.x);
    let mut info = Rect {
        x: left,
        width: bar.x.saturating_sub(left),
        ..scene.statusbar
    };
    let zoom_width = ZOOM_INDICATOR.width() as u16;
    let show_zoom = app.zoom.is_some() && !bar.is_empty() && info.width >= zoom_width;
    if show_zoom {
        info.width -= zoom_width;
        let zoom = Rect::new(info.right(), info.y, zoom_width, info.height);
        line(frame, zoom, ZOOM_INDICATOR, style);
    }
    let indicator_width = PREFIX_UNLOCK_ICON.width() as u16 + u16::from(!show_zoom);
    if app.shortcuts.armed && !bar.is_empty() && info.width >= indicator_width {
        info.width -= indicator_width;
        let icon = Rect::new(info.right(), info.y, indicator_width, info.height);
        line(frame, icon, PREFIX_UNLOCK_ICON, style.fg(GREEN));
    }
    if let Some(notice) = app.notice_text() {
        frame
            .buffer_mut()
            .set_style(scene.statusbar, Style::new().bg(STATUSBAR_BACKGROUND));
        let gap = if bar.is_empty() { 0 } else { STATUS_NOTICE_GAP };
        let area = Rect {
            width: info.width.saturating_sub(gap).min(STATUS_NOTICE_MAX_WIDTH),
            ..info
        };
        if !area.is_empty() {
            let columns = usize::from(area.width);
            let notice: String = notice.split_whitespace().collect::<Vec<_>>().join(" ");
            let text = if notice.width() > columns {
                format!("{}…", clip_text(&notice, columns - 1).trim_end())
            } else {
                notice
            };
            line(frame, area, &text, style);
        }
        return;
    }
    line(
        frame,
        scene.sidebar_open,
        &scene.sidebar_open_label,
        name_style.fg(MUTED),
    );
    let message = scene
        .child_view_status
        .or(app.resize_mode.then_some("Resize"));
    let activity = match (&scene.child_agent_summary, message) {
        (Some((status, label)), Some(message)) => {
            format!("{} {label} · {message}", agent_icon(app, *status))
        }
        (Some((status, label)), None) => format!("{} {label}", agent_icon(app, *status)),
        (None, Some(message)) => message.into(),
        (None, None) => String::new(),
    };
    let name = scene
        .pane_label
        .as_deref()
        .filter(|_| scene.sidebar_open.is_empty())
        .unwrap_or_default();
    let name_width = name.width().min(usize::from(info.width)) as u16;
    line(
        frame,
        Rect {
            width: name_width,
            ..info
        },
        name,
        name_style,
    );
    let separator = if !name.is_empty() && !activity.is_empty() {
        " · "
    } else {
        ""
    };
    info.x += name_width;
    info.width -= name_width;
    line(frame, info, &format!("{separator}{activity}"), style);
    let activity_offset = separator.width();
    if let Some((status, _)) = &scene.child_agent_summary
        && activity_offset < usize::from(info.width)
        && !info.is_empty()
    {
        frame.buffer_mut().set_string(
            info.x + activity_offset as u16,
            info.y,
            agent_icon(app, *status),
            style.fg(status_color(*status)),
        );
    }
}

fn draw_status_input(app: &App, area: Rect, frame: &mut Frame<'_>) {
    if area.is_empty() {
        return;
    }
    frame.render_widget(Clear, area);
    let style = Style::new().fg(Color::White).bg(STATUSBAR_BACKGROUND);
    let width = usize::from(area.width);
    if let Some(text) = app
        .prompt
        .as_ref()
        .and_then(crate::input::Prompt::confirmation)
    {
        let choices = "[y/N]";
        let label = clip_text(&text, width.saturating_sub(choices.len() + 1));
        let separator = if label.is_empty() { "" } else { " " };
        line(frame, area, &format!("{label}{separator}{choices}"), style);
        return;
    }
    let Some((label, value)) = app
        .prompt
        .as_ref()
        .and_then(crate::input::Prompt::rename_input)
    else {
        return;
    };
    let error = app.notice_text().map(|error| format!("{error} · "));
    let label = error.as_deref().unwrap_or(label);
    let label = clip_text(label, width.saturating_sub(3));
    let available = (width - 1).saturating_sub(label.width());
    let mut start = value.len();
    let mut used = 0;
    for (index, grapheme) in value.grapheme_indices(true).rev() {
        used += grapheme.width();
        if used > available {
            break;
        }
        start = index;
    }
    let text = format!("{label}{}", &value[start..]);
    line(frame, area, &text, style);
    if app.host_focused {
        frame.set_cursor_position((area.x + text.width() as u16, area.y));
    }
}

fn draw_switcher_popup(app: &App, scene: &Scene, frame: &mut Frame<'_>) {
    let area = scene.switcher_area;
    if area.is_empty() {
        return;
    }
    frame.render_widget(Clear, area);
    frame.render_widget(switcher_block(area), area);
    let style = Style::new().fg(INK);
    for &(i, row_rect) in &scene.switcher_visible_rows {
        let row = &scene.switcher_rows[i];
        let y = row_rect.y;
        let rect = Rect {
            height: 1,
            ..row_rect
        };
        let selected = i == scene.switcher_selected;
        let current = Some(row.id.as_str())
            == app
                .child_view
                .as_ref()
                .map(|(id, _)| id.as_str())
                .or_else(|| app.current_tab());
        let style = if selected {
            style.bg(NAVIGATOR_ROW)
        } else if current {
            style.bg(ACTIVE_ROW)
        } else {
            style
        };
        if row.tab {
            frame.buffer_mut().set_style(row_rect, style);
            line(
                frame,
                rect,
                &format!(" {}", row.label),
                style.add_modifier(Modifier::BOLD),
            );
            if row_rect.height > 1 {
                let subtitle = Rect::new(
                    rect.x + rect.width.min(1),
                    y + 1,
                    rect.width.saturating_sub(1),
                    1,
                );
                line(
                    frame,
                    subtitle,
                    &row.subtitle,
                    style.fg(if selected {
                        SIDEBAR_TITLE
                    } else {
                        SIDEBAR_SUBTITLE
                    }),
                );
            }
        } else {
            let status = row.status.unwrap_or(Status::Idle);
            let icon = if row.exited {
                "·".into()
            } else {
                agent_icon(app, status)
            };
            let suffix = if row.exited { " (exited)" } else { "" };
            line(
                frame,
                rect,
                &format!(" {}{icon} {}{suffix}", row.branch, row.label),
                style,
            );
            let icon_x = rect.x + (1 + row.branch.width() as u16).min(rect.width);
            if icon_x < rect.right() {
                frame.buffer_mut().set_string(
                    icon_x,
                    y,
                    icon,
                    style.fg(if row.exited {
                        MUTED
                    } else {
                        status_color(status)
                    }),
                );
            }
        }
    }
}

fn agent_icon(app: &App, status: Status) -> String {
    if status == Status::Working {
        AGENT_SPINNER[app.status_phase % AGENT_SPINNER.len()].into()
    } else {
        badge(status).to_string()
    }
}

fn draw_sidebar(app: &App, scene: &Scene, frame: &mut Frame<'_>) {
    if scene.sidebar.is_empty() {
        return;
    }
    frame.render_widget(Clear, scene.sidebar);
    frame.render_widget(
        Block::default()
            .borders(Borders::RIGHT)
            .style(Style::new().fg(INK).bg(PANEL))
            .border_style(Style::new().fg(BORDER)),
        scene.sidebar,
    );
    line(
        frame,
        Rect::new(scene.tree_area.x, scene.sidebar.y, scene.tree_area.width, 1),
        " spaces",
        Style::new()
            .fg(SIDEBAR_SUBTITLE)
            .add_modifier(Modifier::BOLD),
    );
    line(
        frame,
        scene.sidebar_close,
        "«",
        Style::new().fg(SIDEBAR_SUBTITLE),
    );
    for row in &scene.tree {
        let Some(rect) = scene.row_rect(row) else {
            continue;
        };
        let current = Some(&row.space) == app.space_id.as_ref();
        let cursor = app.sidebar && Some(&row.space) == app.tree_selection.as_ref();
        let background = if cursor {
            NAVIGATOR_ROW
        } else if current {
            ACTIVE_ROW
        } else {
            PANEL
        };
        let name_color = if current || cursor {
            SELECTED_ROW_TEXT
        } else {
            SIDEBAR_TITLE
        };
        let style = Style::new().bg(background);
        let buffer = frame.buffer_mut();
        buffer.set_style(rect, style);
        if cursor {
            buffer.set_style(
                Rect::new(scene.sidebar.right() - 1, rect.y, 1, rect.height),
                Style::new().fg(ACCENT),
            );
        }
        if let Some(subtitle) = scene.visible_tree_rect(Rect::new(
            3,
            row.rect.y.saturating_add(1),
            row.rect.width.saturating_sub(3),
            1,
        )) {
            buffer.set_stringn(
                subtitle.x,
                subtitle.y,
                &row.subtitle,
                usize::from(subtitle.width),
                style.fg(if cursor {
                    SIDEBAR_TITLE
                } else {
                    SIDEBAR_SUBTITLE
                }),
            );
        }
        let Some(title) = scene.row_title_rect(row).filter(|title| title.width > 1) else {
            continue;
        };
        let name_style = style.fg(name_color);
        buffer.set_stringn(
            title.x + 1,
            title.y,
            &row.label,
            usize::from(title.width - 1),
            if current {
                name_style.add_modifier(Modifier::BOLD)
            } else {
                name_style
            },
        );
        if let Some(cell) = buffer.cell_mut((title.x + 1, title.y)) {
            cell.set_style(style.fg(row.icon_color).remove_modifier(Modifier::BOLD));
            if row.status == Some(Status::Working) {
                cell.set_symbol(AGENT_SPINNER[app.status_phase % AGENT_SPINNER.len()]);
            }
        }
    }
}

fn help_entries(app: &App) -> impl Iterator<Item = String> + '_ {
    let filter = app.help_search.as_deref().map(str::to_lowercase);
    let header = [
        " Press Ctrl+B, then one key.",
        " Ctrl+B twice  Send Ctrl+B to the pane or page up in Copy mode",
        " Esc           Cancel the prefix",
        " Tab navigation, moves and resize repeat for 600 ms.",
        " Ctrl/Alt+Arrows resize by 1/5 cells.",
        "",
    ]
    .into_iter()
    .filter(move |_| app.help_search.is_none())
    .map(str::to_owned);
    header.chain(
        BINDINGS
            .iter()
            .filter(|binding| binding.visible())
            .filter(move |binding| {
                filter.as_ref().is_none_or(|query| {
                    binding.label.to_lowercase().contains(query)
                        || binding.description.to_lowercase().contains(query)
                })
            })
            .map(|binding| format!(" {:<18} {}", binding.label, binding.description)),
    )
}

fn draw_help(app: &App, scene: &Scene, frame: &mut Frame<'_>, offset: usize) {
    let area = scene.help_area();
    if area.is_empty() {
        return;
    }
    let block = HELP_STYLE.block();
    let content = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    if content.is_empty() {
        return;
    }
    let all = help_entries(app);
    let offset = offset.min(scene.help_max_offset());
    let rows = scene.help_rows();
    for (row, entry) in all.skip(offset).take(rows).enumerate() {
        line(
            frame,
            Rect::new(content.x, content.y + row as u16, content.width, 1),
            &entry,
            Style::new().fg(INK).bg(PANEL),
        );
    }
    let page = match &app.help_search {
        Some(query) => format!(" / {query}"),
        None => " / Filter   Esc Close".into(),
    };
    line(
        frame,
        Rect::new(content.x, content.bottom() - 1, content.width, 1),
        &page,
        Style::new().fg(ACCENT).bg(PANEL),
    );
    if app.help_search.is_some() && app.host_focused {
        frame.set_cursor_position((
            content.x + page.width().min(usize::from(content.width - 1)) as u16,
            content.bottom() - 1,
        ));
    }
}

fn cell_style(cell: &Cell) -> Style {
    let mut style = Style::new();
    if let Some([r, g, b]) = cell.fg {
        style = style.fg(Color::Rgb(r, g, b));
    }
    if let Some([r, g, b]) = cell.bg {
        style = style.bg(Color::Rgb(r, g, b));
    }
    for (bit, flag) in [
        (attr::BOLD, Modifier::BOLD),
        (attr::ITALIC, Modifier::ITALIC),
        (attr::DIM, Modifier::DIM),
        (attr::UNDERLINE, Modifier::UNDERLINED),
        (attr::REVERSE, Modifier::REVERSED),
        (attr::HIDDEN, Modifier::HIDDEN),
        (attr::STRIKE, Modifier::CROSSED_OUT),
        (attr::BLINK, Modifier::SLOW_BLINK),
    ] {
        if cell.attrs & bit != 0 {
            style = style.add_modifier(flag);
        }
    }
    style
}

fn line(frame: &mut Frame<'_>, area: Rect, text: &str, style: Style) {
    if area.is_empty() {
        return;
    }
    let clipped = clip_text(text, usize::from(area.width));
    frame.render_widget(Paragraph::new(clipped).style(style), area);
}

fn divider(frame: &mut Frame<'_>, area: Rect, direction: Direction, focused: Option<Rect>) {
    let symbol = if direction == Direction::Horizontal {
        "│"
    } else {
        "─"
    };
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            if let Some(cell) = frame.buffer_mut().cell_mut((x, y)) {
                let touches_focus = focused.is_some_and(|pane| {
                    (pane.x.saturating_sub(1)..=pane.right()).contains(&x)
                        && (pane.y.saturating_sub(1)..=pane.bottom()).contains(&y)
                });
                cell.set_symbol(symbol)
                    .set_fg(if touches_focus { ACCENT } else { BORDER });
            }
        }
    }
}

// A nested split ends one cell before its parent's divider. Join it only
// where that neighboring cell is already a perpendicular divider.
fn join_dividers(frame: &mut Frame<'_>, scene: &Scene) {
    for item in &scene.dividers {
        let rect = item.rect;
        let ends = match item.direction {
            Direction::Horizontal => [
                (Some(rect.x), rect.y.checked_sub(1), "┬", "┴"),
                (Some(rect.x), Some(rect.bottom()), "┴", "┬"),
            ],
            Direction::Vertical => [
                (rect.x.checked_sub(1), Some(rect.y), "├", "┤"),
                (Some(rect.right()), Some(rect.y), "┤", "├"),
            ],
        };
        for (x, y, tee, opposite) in ends {
            let (Some(x), Some(y)) = (x, y) else { continue };
            if !hit(scene.canvas, x, y) {
                continue;
            }
            let Some(cell) = frame.buffer_mut().cell_mut((x, y)) else {
                continue;
            };
            let straight = match item.direction {
                Direction::Horizontal => "─",
                Direction::Vertical => "│",
            };
            if cell.symbol() == straight {
                cell.set_symbol(tee);
            } else if cell.symbol() == opposite {
                cell.set_symbol("┼");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rimuru_protocol::{LayoutDoc, SpaceInfo};

    #[test]
    fn former_footer_prompts_share_the_statusbar_style() {
        use crate::input::Prompt;

        let mut app = App::default();
        for width in [23, 100] {
            let area = Rect::new(0, 0, width, 24);
            let previous = Scene::new(&app, area);
            app.prompt = Some(Prompt::RenameTab {
                tab: "t1".into(),
                value: "很长的名字太长了🙂".into(),
            });
            let editing = Scene::new(&app, area);
            assert_eq!(editing.canvas, previous.canvas);
            assert_eq!(editing.sidebar, previous.sidebar);
            assert_eq!(editing.status_input.y, editing.statusbar.y);
            assert_eq!(
                editing.status_input.width,
                editing.statusbar.width.div_ceil(2)
            );
            assert!(editing.status_input.right() <= editing.switcher_bar.x);

            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 24)).unwrap();
            terminal
                .draw(|frame| {
                    draw(&mut app, &editing, frame, false);
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let input = editing.status_input;
            assert!((input.x..input.right()).any(|x| buffer[(x, input.y)].symbol() == "🙂"));
            assert_eq!(buffer[(input.x, input.y)].bg, STATUSBAR_BACKGROUND);
            assert_eq!(buffer[(input.x, input.y)].fg, Color::White);
            assert_ne!(buffer[(input.x, area.bottom() - 1)].bg, SELECTED);

            app.prompt = Some(Prompt::ClosePane { pane: "p1".into() });
            let confirmation = Scene::new(&app, area);
            assert_eq!(confirmation.status_input, editing.status_input);
            terminal
                .draw(|frame| {
                    draw(&mut app, &confirmation, frame, false);
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let text: String = (input.x..input.right())
                .map(|x| buffer[(x, input.y)].symbol())
                .collect();
            assert!(text.contains("[y/N]"));
            assert_eq!(buffer[(input.x, input.y)].fg, Color::White);
            assert_eq!(buffer[(input.x, input.y)].bg, STATUSBAR_BACKGROUND);

            app.prompt = None;
        }
    }

    #[test]
    fn built_in_panes_share_navigation_and_nested_splits() {
        use rimuru_protocol::{BuiltinPane, BuiltinView};

        let pane = |id: &str| PaneInfo {
            id: id.into(),
            title: id.into(),
            builtin: None,
            presentation: Default::default(),
            referrer_pane: None,
            window_title: None,
            foreground_program: None,
            foreground_running: false,
            foreground_failed: false,
            status: Status::Idle,
            agent_status: None,
            agent_app: None,
            session_id: None,
            agent_completion: 0,
            cwd: "/".into(),
            git_ref: None,
        };
        let mut files = pane("files");
        files.builtin = Some(BuiltinPane {
            view: BuiltinView::Git,
            anchor: "shell".into(),
        });
        files.referrer_pane = Some("shell".into());
        let mut layout = LayoutDoc::default();
        layout.add_tab("shell".into());
        assert!(layout.root.split("shell", "files", Direction::Horizontal));
        let mut app = App {
            spaces: vec![SpaceInfo {
                id: "project".into(),
                name: "Project".into(),
                auto_name: false,
                cwd: "/".into(),
                worktree: None,
                creating_worktree: false,
                git_ref: None,
                layout_rev: 1,
                tab_history: None,
                layout,
                panes: vec![pane("shell"), files],
                agents: vec![],
            }],
            sidebar_docked: false,
            ..App::default()
        };
        app.select_space("project");
        let area = Rect::new(0, 0, 100, 28);
        let initial = Scene::new(&app, area);
        assert_eq!(
            initial.neighbor(Some("shell"), KeyCode::Right),
            Some("files")
        );
        assert_eq!(
            initial.neighbor(Some("files"), KeyCode::Left),
            Some("shell")
        );

        assert!(
            app.spaces[0]
                .layout
                .root
                .split("files", "below-files", Direction::Vertical)
        );
        app.spaces[0].panes.push(pane("below-files"));
        assert!(app.focus_pane("below-files"));
        for viewport in [area, Rect::new(0, 0, 60, 30)] {
            let split = Scene::new(&app, viewport);
            let geometry = split.measure(&app).unwrap();
            let files = geometry.pane("files").unwrap().cells;
            let below = geometry.pane("below-files").unwrap().cells;
            assert_eq!((files.x, files.width), (below.x, below.width));
            assert_eq!(files.bottom() + 1, below.y);
            assert_eq!(
                split.neighbor(Some("below-files"), KeyCode::Up),
                Some("files")
            );
        }
        app.spaces[0].layout.remove_pane("below-files");
        app.spaces[0].panes.retain(|pane| pane.id != "below-files");
        assert!(app.focus_pane("shell"));

        assert!(
            app.spaces[0]
                .layout
                .root
                .split("shell", "second", Direction::Vertical)
        );
        app.spaces[0].panes.push(pane("second"));
        let split = Scene::new(&app, area);
        let geometry = split.measure(&app).unwrap();
        let top = geometry.pane("shell").unwrap().cells;
        let bottom = geometry.pane("second").unwrap().cells;
        let right = geometry.pane("files").unwrap().cells;
        assert_eq!(top.width, bottom.width);
        assert_eq!(top.bottom() + 1, bottom.y);
        assert_eq!(top.right() + 1, right.x);
        assert_eq!(right.y, top.y);
        assert_eq!(right.bottom(), bottom.bottom());

        assert!(app.focus_pane("files"));
        app.tab_switcher = Some("shell".into());
        let compact = Rect::new(0, 0, 60, 30);
        let narrow = Scene::new(&app, compact);
        let geometry = narrow.measure(&app).unwrap();
        let tool = &geometry.tool_panes[0];
        let source = geometry.pane("shell").unwrap();
        assert_eq!(tool.pane, "files");
        assert_eq!(tool.area.cells.x, source.cells.right() + 1);
        assert_eq!(tool.area.cells.right(), compact.right());
        assert_eq!(
            narrow.neighbor(Some("shell"), KeyCode::Right),
            Some("files")
        );
        let popup = narrow.switcher_area;
        assert!(popup.intersects(tool.area.cells));
        assert_eq!(popup.right(), narrow.switcher_bar.right());
        assert_eq!(popup.y, narrow.switcher_bar.bottom());
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(
            compact.width,
            compact.height,
        ))
        .unwrap();
        terminal
            .draw(|frame| {
                draw(&mut app, &narrow, frame, false);
            })
            .unwrap();
        assert_eq!(
            terminal.backend().buffer()[(popup.right() - 1, popup.y)].symbol(),
            "┐"
        );
    }

    #[test]
    fn copy_reference_popup_wraps_and_stays_above_a_cursor_at_the_bottom() {
        let pane = Rect::new(8, 2, 24, 6);
        let target = "https://example.org/終端/preview?view=full";
        let popup = CopyReferencePopup::new(pane, (22, 5), target, None).unwrap();
        assert_eq!(popup.lines.concat(), target);
        assert_eq!(popup.area.right(), pane.right());
        assert_eq!(popup.area.bottom(), pane.bottom() - 1);
        assert!(popup.area.height > 1);
    }

    #[test]
    fn draw_uses_the_current_buffer_after_a_resize() {
        let mut app = App {
            sidebar: true,
            ..App::default()
        };
        let old_scene = Scene::new(&app, Rect::new(0, 0, 105, 32));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(105, 32)).unwrap();
        terminal.backend_mut().resize(28, 28);

        terminal
            .draw(|frame| assert!(draw(&mut app, &old_scene, frame, false).0))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(27, 27)].symbol(), "│");
    }

    #[tokio::test]
    async fn switcher_displays_nested_agents_and_opens_them_read_only() {
        use crossterm::event::{
            Event, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use rimuru_protocol::{Reply, Request, read_frame, write_frame};
        use tokio::net::UnixStream;
        let mut layout = LayoutDoc::default();
        layout.add_tab("one".into());
        layout.add_tab("two".into());
        layout.rename_tab("two", Some("Logs".into())).unwrap();
        let child = |id: &str, parent: &str, status| ChildAgent {
            id: id.into(),
            parent: parent.into(),
            name: id.into(),
            status: Some(status),
            exited: false,
            agent_app: Some("codex".into()),
            session_id: None,
        };
        let mut app = App {
            spaces: vec![SpaceInfo {
                id: "project".into(),
                name: "Project".into(),
                auto_name: false,
                cwd: "/tmp".into(),
                worktree: None,
                creating_worktree: false,
                git_ref: None,
                layout_rev: 1,
                tab_history: None,
                layout,
                panes: vec![],
                agents: vec![
                    child("coder", "one", Status::Working),
                    child("tester", "coder", Status::Blocked),
                    child("reviewer", "one", Status::Idle),
                ],
            }],
            ..App::default()
        };
        app.reconcile();
        let area = Rect::new(0, 0, 60, 8);
        let closed = Scene::new(&app, area);
        assert_eq!(closed.canvas, Rect::new(0, 1, 60, 7));
        assert_eq!(closed.switcher_bar.right(), area.right());
        assert_eq!(closed.sidebar_open.x, area.x);
        assert_eq!(closed.sidebar_open_label, "Project · Terminal ▸");
        assert!(closed.switcher_area.is_empty());
        assert_eq!(
            closed.child_agent_summary,
            Some((Status::Blocked, "tester".into()))
        );
        assert_eq!(closed.tab_switcher_label, "Tab 1 ▾");

        let (mut sidebar_rpc, _server) = UnixStream::pair().unwrap();
        let click = |rect: Rect| {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: rect.x,
                row: rect.y,
                modifiers: KeyModifiers::NONE,
            })
        };
        app.event(click(closed.sidebar_open), &closed, &mut sidebar_rpc)
            .await
            .unwrap();
        let expanded = Scene::new(&app, area);
        assert!(!expanded.sidebar.is_empty());
        assert!(!expanded.sidebar_close.is_empty());
        app.event(click(expanded.sidebar_close), &expanded, &mut sidebar_rpc)
            .await
            .unwrap();
        assert!(Scene::new(&app, area).sidebar.is_empty());

        app.tab_switcher = Some("two".into());
        let open = Scene::new(&app, area);
        let rows = &open.switcher_rows;
        assert_eq!(open.switcher_area.y, 1);
        assert_eq!(open.switcher_selected, 4);
        assert_eq!(rows[0].label, "Tab 1");
        assert_eq!(rows[0].subtitle, "Terminal");
        assert_eq!(rows[1].branch, "├─ ");
        assert_eq!(rows[2].branch, "│  └─ ");
        assert_eq!(rows[2].label, "tester");
        assert!(!rows[2].tab);
        assert_eq!(rows[4].label, "Logs");
        assert!(rows[4].tab);

        let tall = Scene::new(&app, Rect::new(0, 0, 60, 12));
        let popup = tall.switcher_area;
        assert_eq!(popup.width, 32);
        assert_eq!(tall.switcher_row_at(popup.x + 1, popup.y), None);
        assert_eq!(tall.switcher_row_at(popup.x + 1, popup.y + 1), Some(0));
        assert_eq!(tall.switcher_row_at(popup.x + 1, popup.y + 2), Some(0));
        assert_eq!(tall.switcher_row_at(popup.x + 1, popup.y + 3), Some(1));
        assert_eq!(
            open.switcher_visible_rows
                .last()
                .map(|(i, rect)| (*i, rect.height)),
            Some((4, 2))
        );
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 12)).unwrap();
        terminal
            .draw(|frame| {
                draw_statusbar(&app, &tall, frame);
                draw_switcher_popup(&app, &tall, frame);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(popup.x, popup.y)].symbol(), "┌");
        assert_eq!(buffer[(popup.x, popup.y)].fg, BORDER);
        assert_eq!(buffer[(popup.x, popup.y)].bg, Color::Reset);
        assert_eq!(buffer[(popup.x + 1, popup.y + 3)].bg, Color::Reset);
        assert_eq!(
            buffer[(tall.switcher_bar.x, tall.switcher_bar.y)].bg,
            STATUSBAR_BACKGROUND
        );
        assert_eq!(buffer[(popup.x + 1, popup.y + 2)].bg, ACTIVE_ROW);
        assert_eq!(buffer[(popup.x + 2, popup.y + 1)].symbol(), "T");
        assert_eq!(buffer[(popup.x + 2, popup.y + 2)].symbol(), "T");
        assert_eq!(buffer[(popup.x + 2, popup.y + 2)].fg, SIDEBAR_SUBTITLE);
        let boundary = popup.x;
        let row_y = popup.y + 1;
        let mut row = vec![Cell::default(); usize::from(tall.canvas.width)];
        for x in [boundary - 3, boundary - 1] {
            row[usize::from(x)].text = "中".into();
            row[usize::from(x + 1)].attrs = attr::WIDE_TAIL;
        }
        app.frames.insert(
            "one".into(),
            rimuru_protocol::PaneFrame {
                id: "one".into(),
                rev: 0,
                size: app.metrics.for_rect(tall.canvas),
                rows: vec![vec![Cell::default(); row.len()].into(), row.into()],
                cursor: None,
                cursor_style: None,
                viewport_row: 0,
                images: vec![],
            },
        );
        let selection = app.tab_switcher.take();
        let closed = Scene::new(&app, tall.area());
        terminal
            .draw(|frame| {
                draw(&mut app, &closed, frame, false);
            })
            .unwrap();
        assert_eq!(
            terminal.backend().buffer()[(boundary - 1, row_y)].symbol(),
            "中"
        );
        app.tab_switcher = selection;
        terminal
            .draw(|frame| {
                draw(&mut app, &tall, frame, false);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(boundary - 3, row_y)].symbol(), "中");
        assert_eq!(buffer[(boundary - 1, row_y)].symbol(), " ");
        assert_eq!(buffer[(boundary, row_y)].symbol(), "│");
        app.frames.remove("one");
        app.select_tab("two");
        let logs = Scene::new(&app, area);
        assert_eq!(logs.tab_switcher_label, "Logs ▾");
        assert!(logs.child_agent_summary.is_none());
        terminal
            .draw(|frame| draw_statusbar(&app, &logs, frame))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(logs.sidebar_open.x, 0)].symbol(), "P");
        assert!(
            buffer[(logs.sidebar_open.x, 0)]
                .modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(buffer[(logs.sidebar_open.right() - 1, 0)].symbol(), "▸");
        assert!(
            (logs.sidebar_open.right()..logs.switcher_bar.x)
                .all(|x| buffer[(x, 0)].symbol() == " ")
        );
        assert_eq!(buffer[(logs.switcher_bar.x, 0)].symbol(), "L");
        assert!(
            buffer[(logs.switcher_bar.x, 0)]
                .modifier
                .contains(Modifier::BOLD)
        );
        let gap_x = logs.switcher_bar.x - 1;
        let icon_x = gap_x - PREFIX_UNLOCK_ICON.width() as u16;
        for (armed, symbol) in [(true, PREFIX_UNLOCK_ICON), (false, " ")] {
            app.shortcuts.armed = armed;
            terminal
                .draw(|frame| draw_statusbar(&app, &logs, frame))
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[(icon_x, 0)].symbol(), symbol);
            assert_eq!(buffer[(gap_x, 0)].symbol(), " ");
            if armed {
                assert_eq!(buffer[(icon_x, 0)].fg, GREEN);
            }
            assert_eq!(buffer[(logs.switcher_bar.x, 0)].symbol(), "L");
        }
        app.zoom = app.focus.clone();
        let zoomed = Scene::new(&app, area);
        for (armed, expected) in [(true, "* Z Logs ▾"), (false, "  Z Logs ▾")] {
            app.shortcuts.armed = armed;
            terminal
                .draw(|frame| draw_statusbar(&app, &zoomed, frame))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let switcher = zoomed.switcher_bar;
            let right_text: String = (switcher.x - 4..switcher.right())
                .map(|x| buffer[(x, switcher.y)].symbol())
                .collect();
            assert_eq!(right_text, expected);
            assert!(
                (zoomed.sidebar_open.right()..switcher.x - 4)
                    .all(|x| buffer[(x, switcher.y)].symbol() == " ")
            );
        }
        app.zoom = None;
        app.show_notice(format!("No Git working tree in /{}", "目录/".repeat(80)));
        for width in [48, 120] {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 24)).unwrap();
            let scene = Scene::new(&app, Rect::new(0, 0, width, 24));
            terminal
                .draw(|frame| draw_statusbar(&app, &scene, frame))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let start = scene.statusbar.x;
            let switcher = scene.switcher_bar.x;
            let y = scene.statusbar.y;
            let ellipsis = (start..switcher)
                .find(|&x| buffer[(x, y)].symbol() == "…")
                .unwrap();
            assert_eq!(buffer[(start, y)].symbol(), "N");
            assert!(ellipsis - start < STATUS_NOTICE_MAX_WIDTH);
            assert!(switcher - ellipsis > STATUS_NOTICE_GAP);
            assert!((ellipsis + 1..switcher).all(|x| buffer[(x, y)].symbol() == " "));
            assert_eq!(buffer[(switcher - 1, y)].bg, STATUSBAR_BACKGROUND);
            assert_eq!(buffer[(switcher, y)].symbol(), "L");
        }
        app.notice = None;
        app.select_tab("one");

        app.spaces[0].agents[1].status = Some(Status::Working);
        assert_eq!(
            Scene::new(&app, area).child_agent_summary,
            Some((Status::Working, "2 child agents".into()))
        );
        for agent in &mut app.spaces[0].agents {
            agent.status = Some(Status::Idle);
        }
        let idle = Scene::new(&app, area);
        assert_eq!(
            idle.child_agent_summary,
            Some((Status::Idle, "3 child agents".into()))
        );
        assert_eq!(idle.tab_switcher_label, "Tab 1 ▾");
        app.tab_switcher = Some("tester".into());
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        let prefix = || Event::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
        let menu = Scene::new(&app, area);
        app.event(key(KeyCode::Enter), &menu, &mut client)
            .await
            .unwrap();
        let child = Scene::new(&app, area);
        assert_eq!(app.current_tab(), Some("one"));
        assert_eq!(child.sidebar_open_label, "Project · Codex ▸");
        assert_eq!(child.views.len(), 1);
        assert_eq!(child.views[0].pane, "tester");
        assert!(app.input_pane().is_none());

        // A locked terminal consumes both ordinary input and paste locally.
        for event in [key(KeyCode::Char('x')), Event::Paste("test".into())] {
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                app.event(event, &child, &mut client),
            )
            .await
            .unwrap()
            .unwrap();
        }
        let mut unexpected = [0; 1];
        assert_eq!(
            server.try_read(&mut unexpected).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        terminal
            .draw(|frame| draw_statusbar(&app, &child, frame))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 0)].bg, STATUSBAR_BACKGROUND);
        let text: String = (child.sidebar_open.right()..child.switcher_bar.x)
            .map(|x| buffer[(x, 0)].symbol())
            .collect();
        assert_eq!(text.trim_end(), "Read-only");
        let switcher: String = (child.switcher_bar.x..child.switcher_bar.right())
            .map(|x| buffer[(x, 0)].symbol())
            .collect();
        assert_eq!(switcher, "Tab 1 / coder / tester ▾");

        app.event(prefix(), &child, &mut client).await.unwrap();
        app.event(key(KeyCode::Char('u')), &child, &mut client)
            .await
            .unwrap();
        assert_eq!(app.input_pane(), Some("tester"));
        assert_eq!(
            Scene::new(&app, area).child_view_status,
            Some("Input unlocked")
        );
        let (input, ()) = tokio::join!(
            app.event(key(KeyCode::Char('x')), &child, &mut client),
            async {
                assert!(
                    matches!(read_frame::<Request>(&mut server).await.unwrap(), Some(Request::Key { pane, .. }) if pane == "tester")
                );
                write_frame(&mut server, &Reply::Ok).await.unwrap();
            }
        );
        input.unwrap();
        app.select_tab("one");
        assert!(app.child_view.is_none());
        app.child_view = Some(("reviewer".into(), false));
        let child = Scene::new(&app, area);
        assert_eq!(child.tab_switcher_label, "Tab 1 / reviewer ▾");
        assert!(child.child_agent_summary.is_none());
    }

    #[test]
    fn sidebar_summarizes_each_spaces_selected_tab() {
        let mut layout = LayoutDoc::default();
        layout.add_tab("first".into());
        assert!(layout.root.split("first", "split", Direction::Horizontal));
        layout.add_tab("second".into());

        let pane = |id: &str, title: &str, status| PaneInfo {
            id: id.into(),
            title: title.into(),
            builtin: None,
            presentation: Default::default(),
            referrer_pane: None,
            window_title: None,
            foreground_program: Some(id.into()),
            foreground_running: status == Status::Working,
            foreground_failed: false,
            status,
            agent_status: (status != Status::Idle).then_some(status),
            agent_app: None,
            session_id: None,
            agent_completion: 0,
            cwd: "/tmp".into(),
            git_ref: Some("main".into()),
        };
        let mut app = App {
            spaces: vec![
                SpaceInfo {
                    id: "workspace".into(),
                    name: "Project".into(),
                    auto_name: false,
                    cwd: "/tmp".into(),
                    worktree: None,
                    creating_worktree: false,
                    git_ref: Some("main".into()),
                    agents: vec![],
                    layout_rev: 1,
                    tab_history: None,
                    layout,
                    panes: vec![
                        pane("first", "Shell", Status::Idle),
                        pane("split", "Agent", Status::Blocked),
                        pane("second", "Logs", Status::Working),
                        pane("hidden", "Hidden process", Status::Blocked),
                    ],
                },
                SpaceInfo {
                    id: "empty".into(),
                    name: "Empty".into(),
                    auto_name: false,
                    cwd: "/tmp".into(),
                    worktree: None,
                    creating_worktree: false,
                    git_ref: None,
                    agents: vec![],
                    layout_rev: 1,
                    tab_history: None,
                    layout: LayoutDoc::default(),
                    panes: vec![],
                },
            ],
            sidebar_docked: false,
            ..App::default()
        };
        let area = Rect::new(0, 0, 100, 30);
        app.reconcile();
        assert_eq!(app.current_tab(), Some("first"));
        assert_eq!(
            Scene::new(&app, area).sidebar_open_label,
            "Project · first ▸"
        );
        app.spaces[0].panes[0].agent_app = Some("opencode".into());
        app.sidebar_docked = true;
        let docked = Scene::new(&app, area);
        assert!(docked.sidebar_open.is_empty());
        assert_eq!(docked.pane_label.as_deref(), Some("OpenCode"));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(area.width, area.height))
                .unwrap();
        terminal
            .draw(|frame| draw_statusbar(&app, &docked, frame))
            .unwrap();
        let first = &terminal.backend().buffer()[(docked.statusbar.x, docked.statusbar.y)];
        assert_eq!(first.symbol(), "O");
        assert!(first.modifier.contains(Modifier::BOLD));
        app.spaces[0].panes[0].agent_app = None;
        app.spaces[0].panes[0].foreground_program = None;
        for tool in [crate::Tool::Git, crate::Tool::Files] {
            let title = tool.title();
            app.spaces[0].panes[0].presentation.tool = Some(tool);
            let opening_tool = Scene::new(&app, area);
            assert_eq!(opening_tool.pane_label.as_deref(), Some(title));
            assert_eq!(opening_tool.tree[0].subtitle, format!("{title} · main"));
            assert_eq!(opening_tool.switcher_rows[0].subtitle, title);
        }
        app.spaces[0].panes[0].presentation.tool = None;
        app.spaces[0].panes[0].foreground_program = Some("first".into());
        app.sidebar_docked = false;
        app.spaces[0].panes[1].git_ref = Some("feature/split".into());
        app.spaces[0].panes[2].git_ref = None;
        let rows = tree_rows(&app, 34);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].label, "! Project");
        assert_eq!(rows[0].subtitle, "first · main");
        assert_eq!(Scene::new(&app, area).tab_switcher_label, "Tab 1 ▾");
        assert_eq!(Scene::new(&app, area).switcher_rows[0].subtitle, "first");
        assert_eq!(rows[0].status, Some(Status::Blocked));

        assert!(app.focus_pane("split"));
        app.spaces[0].panes[1].agent_app = Some("opencode".into());
        assert_eq!(tree_rows(&app, 34)[0].subtitle, "OpenCode · feature/split");
        assert_eq!(Scene::new(&app, area).switcher_rows[0].subtitle, "OpenCode");
        app.select_space("empty");
        assert_eq!(tree_rows(&app, 34)[0].subtitle, "OpenCode · feature/split");
        app.select_space("workspace");
        assert_eq!(app.focus.as_deref(), Some("split"));

        app.select_tab("second");
        assert_eq!(tree_rows(&app, 34)[0].subtitle, "second");
        app.spaces[0].panes[2].git_ref = Some("HEAD abc1234".into());
        assert_eq!(tree_rows(&app, 34)[0].subtitle, "second");
        app.spaces[0].worktree = Some(rimuru_protocol::WorktreeInfo {
            root: "/tmp/Project".into(),
        });
        app.spaces[0].git_ref = Some("HEAD b35c1c5".into());
        app.spaces[0].creating_worktree = true;
        assert_eq!(tree_rows(&app, 34)[0].subtitle, "Creating worktree…");
        app.spaces[0].creating_worktree = false;
        assert_eq!(tree_rows(&app, 34)[0].subtitle, "second · (b35c1c5)");
        app.spaces[0].git_ref = Some("feature/worktree".into());
        assert_eq!(tree_rows(&app, 34)[0].subtitle, "second · feature/worktree");
        app.spaces[0].worktree = None;
        assert_eq!(tree_rows(&app, 34)[0].status, Some(Status::Working));
        let agent = &mut app.spaces[0].panes[2];
        agent.agent_status = Some(Status::Idle);
        agent.agent_completion = 1;
        assert_eq!(tree_rows(&app, 34)[0].label, "✓ Project");
        assert!(app.mark_visible_agent_completions_seen(&Scene::new(&app, area)));
        assert_eq!(tree_rows(&app, 34)[0].label, "○ Project");
        assert_eq!(tree_rows(&app, 34)[0].icon_color, GREEN);

        app.spaces[0].panes[2].agent_status = None;
        for (running, failed, icon, color) in [
            (false, false, "○", GREEN),
            (true, false, "●", COMMAND_RUNNING),
            (false, true, "●", ERROR),
        ] {
            let command = &mut app.spaces[0].panes[2];
            command.foreground_running = running;
            command.foreground_failed = failed;
            let row = &tree_rows(&app, 34)[0];
            assert_eq!(row.label, format!("{icon} Project"));
            assert_eq!(row.icon_color, color);
            assert!(!Scene::new(&app, area).has_visible_spinner());
        }

        app.sidebar = true;
        app.tree_selection = Some("empty".into());
        let floating = Scene::new(&app, area);
        assert_eq!(floating.sidebar, Rect::new(0, 0, 34, 30));
        assert_eq!(floating.canvas.x, 0);
        assert_eq!(floating.statusbar.x, floating.sidebar.right());
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| draw_sidebar(&app, &floating, frame))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(
            (1..7).map(|x| buffer[(x, 0)].symbol()).collect::<String>(),
            "spaces"
        );
        assert_eq!(buffer[(1, 0)].fg, SIDEBAR_SUBTITLE);
        assert!(buffer[(1, 0)].modifier.contains(Modifier::BOLD));
        assert!((0..33).all(|x| buffer[(x, 1)].symbol() == " "));
        assert_eq!(buffer[(1, 2)].symbol(), "●");
        assert_eq!(buffer[(1, 2)].fg, ERROR);
        assert!(!buffer[(1, 2)].modifier.contains(Modifier::BOLD));
        assert_eq!(buffer[(3, 2)].symbol(), "P");
        assert_eq!(buffer[(3, 2)].fg, SELECTED_ROW_TEXT);
        assert!(buffer[(3, 2)].modifier.contains(Modifier::BOLD));
        assert_eq!(buffer[(3, 3)].symbol(), "s");
        assert_eq!(buffer[(3, 3)].fg, SIDEBAR_SUBTITLE);
        assert_eq!(buffer[(3, 3)].bg, ACTIVE_ROW);
        assert_eq!(buffer[(3, 4)].bg, NAVIGATOR_ROW);

        app.select_tab("first");
        assert!(app.focus_pane("first"));
        app.sidebar_width = 43;
        app.sidebar_docked = true;
        app.sidebar = false;
        let docked = Scene::new(&app, area);
        assert_eq!(docked.sidebar, Rect::new(0, 0, 43, 30));
        assert_eq!(docked.views[0].rect.x, docked.sidebar.right());
        assert!(docked.status_input.is_empty());
        let root = &mut app.spaces[0].layout.root;
        assert!(root.split("first", "bottom-left", Direction::Vertical));
        let joined = Scene::new(&app, area);
        let vertical = joined
            .dividers
            .iter()
            .find(|divider| divider.direction == Direction::Horizontal)
            .unwrap();
        let horizontal = joined
            .dividers
            .iter()
            .find(|divider| divider.direction == Direction::Vertical)
            .unwrap();
        let junction = (vertical.rect.x, horizontal.rect.y);
        terminal
            .draw(|frame| assert!(!draw(&mut app, &joined, frame, false).0))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(joined.canvas.y, 1);
        assert_eq!(joined.statusbar, Rect::new(43, 0, 57, 1));
        assert_eq!(buffer[(42, 0)].symbol(), "│");
        assert_eq!(buffer[(43, 0)].bg, STATUSBAR_BACKGROUND);
        assert_eq!(joined.switcher_bar.y, 0);
        assert_eq!(joined.switcher_bar.right(), area.right());
        assert_eq!(buffer[junction].symbol(), "┤");
        assert_eq!(buffer[(junction.0, junction.1 - 1)].fg, ACCENT);
        assert_eq!(buffer[(junction.0, junction.1 + 1)].fg, BORDER);
        let sidebar_edge = &buffer[(joined.sidebar.right() - 1, junction.1)];
        assert_eq!(sidebar_edge.symbol(), "├");
        assert_eq!(sidebar_edge.fg, BORDER);

        assert!(
            app.spaces[0]
                .layout
                .root
                .split("split", "bottom-right", Direction::Vertical)
        );
        let crossed = Scene::new(&app, area);
        terminal
            .draw(|frame| assert!(!draw(&mut app, &crossed, frame, false).0))
            .unwrap();
        assert_eq!(terminal.backend().buffer()[junction].symbol(), "┼");

        app.sidebar_hidden = true;
        assert!(Scene::new(&app, area).sidebar.is_empty());
    }
}
